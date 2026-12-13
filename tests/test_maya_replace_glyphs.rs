#[path = "common/maya.rs"]
mod fixture;

use pdf_oxide::fonts::{bundled::DEJAVU_SANS, TrueTypeFont};
use pdf_oxide::maya::glyphs::GlyphId;
use pdf_oxide::maya::layout::Alignment;
use pdf_oxide::maya::{FontChoice, MayaDocument, Replacement, ReplacementKind};
use pdf_oxide::object::{Object, ObjectRef};
use pdf_oxide::writer::{build_embedded_font_objects, EmbeddedFont, ObjectSerializer};
use pdf_oxide::PdfDocument;
use std::collections::BTreeMap;

const GRID: &str = "0.8 g 20 100 160 20 re f 20 120 160 20 re f 20 140 160 20 re f 20 160 160 20 re f\n";

fn stream(entries: &str, contents: &[u8]) -> Vec<u8> {
    let mut data = format!("<< /Length {} {entries} >>\nstream\n", contents.len()).into_bytes();
    data.extend(contents);
    data.extend(b"\nendstream");
    data
}

fn page(contents: &str, resources: &str, extra: Vec<Vec<u8>>) -> MayaDocument {
    page_with_entries(contents, resources, "", extra)
}

fn page_with_entries(contents: &str, resources: &str, entries: &str, extra: Vec<Vec<u8>>) -> MayaDocument {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 200 200] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << {resources} >> {entries} >>").into_bytes(),
        stream("", contents.as_bytes()),
    ];
    objects.extend(extra);
    MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap()
}

fn embedded_secret(secret: &str) -> (MayaDocument, Vec<GlyphId>) {
    secret_fixture(secret, false)
}

fn secret_fixture(secret: &str, nested: bool) -> (MayaDocument, Vec<GlyphId>) {
    let mut font = EmbeddedFont::from_data(None, DEJAVU_SANS.to_vec()).unwrap();
    let glyphs = font.encode_string(secret);
    let mut next = 5;
    let (ids, objects, remapper) = build_embedded_font_objects(&mut font, || {
        let id = next;
        next += 1;
        id
    }).unwrap();
    let code = |gid| format!("{:04X}", remapper.get(gid).unwrap());
    // Vary both source show segmentation and the glyph composition of its subset.
    let show = glyphs.iter().map(|&gid| format!("<{}> Tj\n", code(gid))).collect::<String>();
    let contents = format!(
        "{GRID}0 g BT /Secret 10 Tf 1 0 0 1 23 107 Tm {show} ET\n\
         BT /Public 10 Tf 1 0 0 1 23 127 Tm (Public) Tj\n\
         1 0 0 1 23 147 Tm (Label) Tj 1 0 0 1 23 167 Tm (Short) Tj ET"
    );
    let resources = format!(
        "/Font << /Secret {} 0 R /Public << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>",
        ids.type0,
    );
    let serializer = ObjectSerializer::new();
    let mut objects: Vec<_> = objects.into_iter().map(|(_, obj)| serializer.serialize(&obj)).collect();
    let doc = if nested {
        let clipped = format!("q 1 0 0 1 1 1 cm 16 100 170 80 re W n\n{contents}\nQ");
        objects.push(stream(
            &format!("/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Matrix [2 0 0 2 4 8] /Resources << {resources} >>"),
            clipped.as_bytes(),
        ));
        objects.push(stream(
            &format!("/Type /XObject /Subtype /Form /BBox [0 0 400 420] /Resources << /XObject << /Child {next} 0 R >> >>"),
            b"/Child Do",
        ));
        page("q 0.45 0 0 0.45 5 5 cm /Parent Do Q", &format!("/XObject << /Parent {} 0 R >>", next + 1), objects)
    } else {
        page(&contents, &resources, objects)
    };
    let affected = doc.page_glyphs(0).unwrap().into_iter()
        .filter(|g| g.font_resource.as_deref() == Some("Secret")).map(|g| g.id).collect();
    (doc, affected)
}

#[test]
fn test_nested_form_replacement_is_independent_and_scrubs_its_fonts() {
    let mut expected = None;
    for secret in ["Jo", "Christopher", "iiii", "WWWW"] {
        let (doc, affected) = secret_fixture(secret, true);
        let original = doc.page_trace(0).unwrap().glyphs.into_iter()
            .find(|g| g.glyph.id == affected[0]).unwrap();
        let (bytes, report) = doc.replace_glyphs(&[(0, vec![Replacement {
            affected, fake: "Ada".into(),
        }])].into()).unwrap();
        assert_eq!(report.slots_replaced, 1, "{report:?}");
        assert!(report.font_scrub_flags.is_empty(), "{report:?}");
        let output = MayaDocument::from_bytes(bytes.clone()).unwrap().page_trace(0).unwrap();
        let fake = output.glyphs.iter().find(|g| g.glyph.unicode.as_ref() == "A").unwrap();
        assert_eq!(fake.glyph.id.path.len(), 2);
        assert_eq!(fake.ctm, original.ctm);
        assert_eq!(fake.glyph.fill, original.glyph.fill);
        assert!((fake.glyph.effective_size - original.glyph.effective_size).abs() <= 0.01);
        assert!((fake.glyph.origin.y - original.glyph.origin.y).abs() <= 0.25);
        assert_eq!(output.clips[fake.clip.unwrap()].path[0].rectangle,
            doc.page_trace(0).unwrap().clips[original.clip.unwrap()].path[0].rectangle);
        let pdf = PdfDocument::from_bytes(bytes.clone()).unwrap();
        assert_eq!(assert_private_outline_is_absent(&pdf), 1);
        assert!(!pdf.extract_text(0).unwrap().contains(secret));
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "different nested Form output for {secret}");
        } else {
            expected = Some(bytes);
        }
    }
}

#[test]
fn test_shared_form_replaces_only_selected_invocation() {
    let mut expected = None;
    for secret in ["Jo", "Christopher", "iiii", "WWWW"] {
        // Both invocations show code 88. The caller chooses independent fonts
        // for the private and public uses of the exact same Form stream.
        let unicode = secret.encode_utf16().map(|n| format!("{n:04X}")).collect::<String>();
        let cmap = format!("/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
            1 begincodespacerange <00> <FF> endcodespacerange \
            1 beginbfchar <58> <{unicode}> endbfchar endcmap CMapName currentdict defineresource pop end end");
        let doc = page(
            "q BT /Private 10 Tf ET /Shared Do Q q 1 0 0 1 0 100 cm BT /Public 10 Tf ET /Shared Do Q",
            "/XObject << /Shared 5 0 R >> /Font << /Private 6 0 R /Public 7 0 R >>",
            vec![
                stream("/Type /XObject /Subtype /Form /BBox [0 0 190 90] /Resources << >>",
                    b"BT 1 0 0 1 20 30 Tm (X) Tj ET"),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 8 0 R >>".to_vec(),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                stream("", cmap.as_bytes()),
            ],
        );
        let glyphs = doc.page_glyphs(0).unwrap();
        assert_eq!(glyphs[0].unicode.as_ref(), secret);
        assert_eq!(glyphs[1].unicode.as_ref(), "X");
        assert_eq!(glyphs[0].forms, glyphs[1].forms);
        let (bytes, report) = doc.replace_glyphs(&[(0, vec![Replacement {
            affected: vec![glyphs[0].id.clone()], fake: "Ada".into(),
        }])].into()).unwrap();
        assert_eq!(report.slots_replaced, 1, "{report:?}");
        let output = MayaDocument::from_bytes(bytes.clone()).unwrap().page_glyphs(0).unwrap();
        let text: String = output.iter().map(|g| g.unicode.as_ref()).collect();
        assert_eq!(text, "AdaX");
        assert_eq!(output[3].origin, glyphs[1].origin);
        assert_ne!(output[0].forms, output[3].forms);
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "different shared Form output for {secret}");
        } else {
            expected = Some(bytes);
        }
    }
}

#[test]
fn test_replacement_bytes_are_independent_of_secret_width_length_and_subset() {
    let mut expected = None;
    for secret in ["Jo", "Christopher", "iiii", "WWWW"] {
        let (doc, affected) = embedded_secret(secret);
        let (bytes, report) = doc.replace_glyphs(&[(0, vec![Replacement {
            affected, fake: "Ada".into(),
        }])].into()).unwrap();
        assert_eq!(report.slots_replaced, 1, "{report:?}");
        assert!(report.font_scrub_flags.is_empty(), "{report:?}");
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "different PDF for {secret}");
        } else {
            expected = Some(bytes);
        }
    }
}

#[test]
fn test_replacement_removes_secret_from_extraction_and_font_programs() {
    let secret = "WWWW";
    let (doc, affected) = embedded_secret(secret);
    let (bytes, report) = doc.replace_glyphs(&[(0, vec![Replacement {
        affected, fake: "Ada".into(),
    }])].into()).unwrap();
    assert_eq!(report.slots_replaced, 1);
    let pdf = PdfDocument::from_bytes(bytes).unwrap();
    let text = pdf.extract_text(0).unwrap();
    assert!(text.contains("Ada"), "{text:?}");
    assert!(!text.contains(secret), "{text:?}");

    assert_eq!(assert_private_outline_is_absent(&pdf), 1);
}

fn assert_private_outline_is_absent(pdf: &PdfDocument) -> usize {
    let original = ttf_parser::Face::parse(DEJAVU_SANS, 0).unwrap();
    let private = original.glyph_index('W').unwrap();
    let private_bounds = original.glyph_bounding_box(private).unwrap();
    let mut programs = 0;
    for id in pdf.all_object_ids() {
        let object = pdf.load_object(ObjectRef::new(id, 0)).unwrap();
        if let Some(Object::Reference(program)) = object.as_dict().and_then(|dict| dict.get("FontFile2")) {
            programs += 1;
            let data = pdf.load_object(*program).unwrap().decode_stream_data().unwrap();
            let face = ttf_parser::Face::parse(&data, 0).unwrap();
            assert!(face.glyph_index('W').is_none());
            for gid in 0..face.number_of_glyphs() {
                assert_ne!(face.glyph_bounding_box(ttf_parser::GlyphId(gid)), Some(private_bounds));
            }
        }
    }
    programs
}

#[test]
fn test_replacement_preserves_run_style_and_flows_the_public_line() {
    let font = TrueTypeFont::parse(DEJAVU_SANS).unwrap();
    let widths: Vec<_> = (32u32..=126).map(|ch| {
        font.glyph_id(ch).map_or(0, |gid| font.glyph_width(gid)).to_string()
    }).collect();
    let resources = format!(
        "/Font << /F << /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+DejaVuSans \
         /Encoding /WinAnsiEncoding /FirstChar 32 /LastChar 126 /Widths [{}] /FontDescriptor 5 0 R >> >>",
        widths.join(" ")
    );
    let descriptor = b"<< /Type /FontDescriptor /FontName /ABCDEF+DejaVuSans /Flags 32 \
        /FontBBox [-1021 -463 1793 1232] /ItalicAngle 0 /Ascent 928 /Descent -236 /CapHeight 730 /StemV 80 /FontFile2 6 0 R >>".to_vec();
    let contents = format!(
        "{GRID}0 g BT /F 10 Tf 1 0 0 1 23 127 Tm (Ada) Tj\n\
         1 0 0 1 23 147 Tm (Ada public) Tj 1 0 0 1 23 167 Tm (Ada) Tj ET\n\
         q 0.2 0.3 0.4 rg 0.7 G 0.5 w BT /F 8 Tf 2 Tr 92 Tz 0.1 Tc 0.2 Tw 0.15 Ts\n\
         1 0 0 1 23 107 Tm (Ada ) Tj (WWWW) Tj ( public) Tj ET Q"
    );
    let doc = page(&contents, &resources, vec![descriptor, stream("", DEJAVU_SANS)]);
    let trace = doc.page_trace(0).unwrap();
    let original = trace.glyphs.iter().find(|g| g.glyph.unicode.as_ref() == "W").unwrap();
    let affected: Vec<_> = trace.glyphs.iter().filter(|g| g.glyph.unicode.as_ref() == "W")
        .map(|g| g.glyph.id.clone()).collect();
    let slots = doc.layout_slots(0, &affected).unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].alignment, Alignment::Start);
    let expected_x = slots[0].container[0] + slots[0].padding_left;
    let (bytes, report) = doc.replace_glyphs(&[(0, vec![Replacement {
        affected, fake: "Ada".into(),
    }])].into()).unwrap();
    assert_eq!(report.slots_replaced, 1, "{report:?}");
    assert_eq!(report.font_choices.get(&FontChoice::Embedded), Some(&1));

    let pdf = PdfDocument::from_bytes(bytes.clone()).unwrap();
    assert_eq!(assert_private_outline_is_absent(&pdf), 1);
    let output = MayaDocument::from_bytes(bytes).unwrap().page_trace(0).unwrap();
    let rebuilt: Vec<_> = output.glyphs.iter().filter(|g| g.glyph.render_mode == 2).collect();
    let line: String = rebuilt.iter().map(|g| g.glyph.unicode.as_ref()).collect();
    assert_eq!(line, "Ada Ada public");
    assert!((rebuilt[0].glyph.rendering_matrix.e - expected_x).abs() <= 0.25);
    let fake = &rebuilt[4].glyph;
    let base = |name: &str| name.rsplit('+').next().unwrap().to_owned();
    assert_eq!(base(&fake.base_font), base(&original.glyph.base_font));
    assert_eq!(fake.effective_size, original.glyph.effective_size);
    assert_eq!(fake.fill, original.glyph.fill);
    assert_eq!(fake.stroke, original.glyph.stroke);
    assert_eq!(fake.rise, original.glyph.rise);
    assert_eq!(fake.character_spacing, original.glyph.character_spacing);
    assert_eq!(fake.word_spacing, original.glyph.word_spacing);
    assert_eq!(fake.horizontal_scaling, original.glyph.horizontal_scaling);
    assert!((fake.rendering_matrix.f - original.glyph.rendering_matrix.f).abs() <= 0.25);
    let original_suffix = trace.glyphs.iter().find(|g| g.glyph.render_mode == 2 && g.glyph.unicode.as_ref() == "p").unwrap();
    assert!(rebuilt[8].glyph.rendering_matrix.e < original_suffix.glyph.rendering_matrix.e);
}

#[test]
fn test_empty_and_conflicting_selections() {
    let (doc, affected) = embedded_secret("Jo");
    let invalid = Replacement { affected: vec![affected[0].clone()], fake: "Ada".into() };
    assert!(doc.replace_glyphs(&[(0, vec![invalid.clone(), invalid])].into()).is_err());
    let (bytes, report) = doc.replace_glyphs(&[(0, vec![Replacement {
        affected, fake: String::new(),
    }])].into()).unwrap();
    assert_eq!(report.slots_replaced, 1);
    assert!(report.font_choices.is_empty());
    assert!(!report.entries.iter().any(|entry| entry.kind == ReplacementKind::MissingGlyph));
    let pdf = PdfDocument::from_bytes(bytes).unwrap();
    assert!(!pdf.extract_text(0).unwrap().contains("Jo"));
}

fn replace_value(
    doc: &MayaDocument,
    affected: Vec<GlyphId>,
    fake: &str,
) -> (Vec<u8>, pdf_oxide::maya::ReplacementReport) {
    doc.replace_glyphs(&BTreeMap::from([(0, vec![Replacement { affected, fake: fake.into() }])]))
        .unwrap()
}

#[test]
fn test_multiline_replacement_is_independent_of_source_wrapping() {
    let fonts = "/Font << /Regular << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>         /Bold << /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >> >>";
    let fake = "Willow Park Cooperative with an office near the public library";
    let mut expected = None;
    for (source, glyph_count, source_lines) in [
        ("(Al) Tj", 2, 1),
        ("(XXXXXXXXXXXXXXXXXX) Tj T* (YYYYYYYYYYYYY) Tj", 31, 2),
    ] {
        let contents = format!(
            "0.2 g BT 14 TL /Bold 10 Tf 1 0 0 1 20 155 Tm (Contact: ) Tj \
             0 g /Regular 10 Tf {source} 0.2 g /Bold 10 Tf ( has moved) Tj ET"
        );
        let doc = page("/F Do", "/XObject << /F 5 0 R >>", vec![stream(
            &format!("/Type /XObject /Subtype /Form /BBox [20 100 178 170] /Resources << {fonts} >>"),
            contents.as_bytes(),
        )]);
        let affected: Vec<_> = doc.page_glyphs(0).unwrap().into_iter()
            .filter(|g| g.font_resource.as_deref() == Some("Regular")).map(|g| g.id).collect();
        assert_eq!(affected.len(), glyph_count);
        let (bytes, report) = replace_value(&doc, affected, fake);
        assert_eq!(report.slots_replaced, 1, "{report:?}");
        assert_eq!(report.multi_line_units, source_lines - 1);
        assert_eq!(report.selected_glyphs_verified, glyph_count);
        assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::ParagraphLineCountDelta));
        assert!(!report.entries.iter().any(|e| e.kind == ReplacementKind::FakeOverflow), "{report:?}");
        let result = MayaDocument::from_bytes(bytes.clone()).unwrap().page_glyphs(0).unwrap();
        let contact: String = result.iter().take(8).map(|g| g.unicode.as_ref()).collect();
        assert_eq!(contact, "Contact:");
        let public_style = &result[0];
        let suffix = result.last().unwrap();
        assert_eq!(public_style.base_font, suffix.base_font);
        assert!(public_style.base_font.contains("Bold"));
        assert_eq!(public_style.fill, suffix.fill);
        assert_eq!(public_style.fill.components.as_slice(), &[0.2]);
        assert!(result.iter().any(|g| g.unicode.as_ref() == "W" && g.fill.components.as_slice() == &[0.0]));
        assert!(result.last().unwrap().origin.y > result[0].origin.y);
        assert!(!result.iter().any(|g| matches!(g.unicode.as_ref(), "X" | "Y")));
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "different PDF after crossing the source wrap threshold");
        } else {
            expected = Some(bytes);
        }
    }
}

#[test]
fn test_uncovered_fake_requires_opt_in_before_removal() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let doc = page(
        "BT /F 10 Tf 1 0 0 1 20 150 Tm (Contact: PRIVATE) Tj ET",
        fonts,
        vec![],
    );
    let affected = doc.page_glyphs(0).unwrap().into_iter().skip("Contact: ".len())
        .map(|g| g.id).collect();
    let requests = BTreeMap::from([(0, vec![Replacement { affected, fake: "\u{10fffd}".into() }])]);
    assert!(doc.replace_glyphs(&requests).is_err());
    let (bytes, report) = doc.replace_glyphs_with_options(&requests, true).unwrap();
    assert_eq!(report.slots_replaced, 0);
    assert_eq!(report.slots_removed, 1);
    assert_eq!(report.selected_glyphs_verified, "PRIVATE".len());
    assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::MissingGlyph));
    let result = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    assert_eq!(result.iter().map(|g| g.unicode.as_ref()).collect::<String>(), "Contact: ");
}

#[test]
fn test_single_line_fit_uses_only_fake_width_and_clips_to_cell() {
    for (count, flags) in [
        (12, vec![]),
        (18, vec![ReplacementKind::HorizontalCompression]),
        (20, vec![ReplacementKind::HorizontalCompression, ReplacementKind::FontSizeReduction]),
        (35, vec![ReplacementKind::FakeOverflow]),
    ] {
        let fake = "W".repeat(count);
        let mut expected = None;
        for secret in ["Jo", "Christopher"] {
            let (doc, affected) = embedded_secret(secret);
            let (bytes, report) = replace_value(&doc, affected, &fake);
            assert_eq!(report.slots_replaced, 1, "{report:?}");
            let fit: Vec<_> = report.entries.iter().map(|e| e.kind).filter(|kind| matches!(
                kind, ReplacementKind::HorizontalCompression | ReplacementKind::FontSizeReduction
                    | ReplacementKind::WrappedToFit | ReplacementKind::FakeOverflow
            )).collect();
            assert_eq!(fit, flags, "{count}: {report:?}");
            let trace = MayaDocument::from_bytes(bytes.clone()).unwrap().page_trace(0).unwrap();
            let painted: Vec<_> = trace.glyphs.iter().filter(|g| g.glyph.unicode.as_ref() == "W").collect();
            assert_eq!(painted.len(), count);
            if flags.contains(&ReplacementKind::FakeOverflow) {
                assert!(painted.last().unwrap().clip.is_some());
                assert!(!painted.last().unwrap().paint_enabled);
            } else {
                assert!(painted.iter().all(|g| g.paint_enabled));
            }
            if let Some(expected) = &expected {
                assert!(bytes == *expected, "fit with {count} letters depended on the secret");
            } else {
                expected = Some(bytes);
            }
        }
    }
}

#[test]
fn test_single_line_fit_wraps_in_public_cell_and_clips_excess_lines() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let word = "W".repeat(14);
    for words in [2, 3] {
        let fake = vec![word.as_str(); words].join(" ");
        let mut expected = None;
        for secret in ["Al", "Christopher"] {
            let doc = page(&format!(
                "0.8 g 20 40 160 30 re f 20 70 160 30 re f 20 100 160 30 re f 20 130 160 30 re f                  0 g BT /F 10 Tf 12 TL                  1 0 0 1 23 62 Tm (Public) Tj 1 0 0 1 23 92 Tm (Ready) Tj                  1 0 0 1 23 122 Tm ({secret}) Tj 1 0 0 1 23 152 Tm (Done) Tj ET"
            ), fonts, vec![]);
            let affected = doc.page_glyphs(0).unwrap().into_iter().skip("PublicReady".len())
                .take(secret.len()).map(|g| g.id).collect();
            let (bytes, report) = replace_value(&doc, affected, &fake);
            assert_eq!(report.slots_replaced, 1, "{report:?}");
            let has = |kind| report.entries.iter().any(|e| e.kind == kind);
            assert!(has(ReplacementKind::WrappedToFit), "{report:?}");
            assert!(has(ReplacementKind::ParagraphLineCountDelta), "{report:?}");
            assert_eq!(has(ReplacementKind::FakeOverflow), words == 3);
            let glyphs = MayaDocument::from_bytes(bytes.clone()).unwrap().page_glyphs(0).unwrap();
            let painted: Vec<_> = glyphs.iter().filter(|g| g.unicode.as_ref() == "W").collect();
            assert_eq!(painted.len(), 14 * words);
            assert!((painted[14].origin.y - painted[0].origin.y - 12.0).abs() < 0.01);
            assert!(painted.iter().all(|g| g.font_size == 10.0 && g.horizontal_scaling == 1.0));
            if let Some(expected) = &expected {
                assert!(bytes == *expected, "wrapped output depended on the secret");
            } else {
                expected = Some(bytes);
            }
        }
    }
}

#[test]
fn test_multiline_justification_stretches_only_nonfinal_lines() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let doc = page(
        "0.8 g 20 10 160 45 re f 20 55 160 45 re f 20 100 160 45 re f 20 145 160 45 re f          0 g BT /F 10 Tf 14 TL 12 Tw          1 0 0 1 23 45 Tm (one two three four five) Tj          1 0 0 1 23 90 Tm (one two three four five) Tj          1 0 0 1 23 135 Tm (one two three four five) Tj          0 Tw 1 0 0 1 23 180 Tm (PRIVATE) Tj ET",
        fonts,
        vec![],
    );
    let affected: Vec<_> = doc.page_glyphs(0).unwrap().into_iter()
        .skip(3 * "one two three four five".len()).map(|g| g.id).collect();
    let slots = doc.layout_slots(0, &affected).unwrap();
    assert_eq!(slots[0].alignment, Alignment::Justified);
    let fake = "A new location will open beside the public library";
    let (bytes, report) = replace_value(&doc, affected, fake);
    assert_eq!(report.slots_replaced, 1, "{report:?}");
    let trace = MayaDocument::from_bytes(bytes).unwrap().page_trace(0).unwrap();
    let first: Vec<_> = trace.glyphs.iter().filter(|g| g.glyph.text_matrix.f == 180.0).collect();
    let last: Vec<_> = trace.glyphs.iter().filter(|g| g.glyph.text_matrix.f == 166.0).collect();
    assert!(first.iter().flat_map(|g| &g.tj_before).any(|a| a.displacement.x > 1.0));
    assert!(!last.iter().flat_map(|g| &g.tj_before).any(|a| a.displacement.x > 1.0));
    assert!(last.iter().all(|g| g.glyph.word_spacing == 0.0));
}

#[test]
fn test_reflow_moves_public_heading_within_the_same_painted_container() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let doc = page(
        "0.8 g 20 20 160 160 re f 0 g BT /F 10 Tf 12 TL          1 0 0 1 23 160 Tm (Contact PRIVATE at) Tj T* (the library.) Tj          0.2 g 1 0 0 1 23 132 Tm (Public section heading) Tj ET",
        fonts,
        vec![],
    );
    let glyphs = doc.page_glyphs(0).unwrap();
    let title = glyphs.iter().find(|g| g.unicode.as_ref() == "P" && g.fill.components.as_slice() == &[0.2])
        .unwrap();
    let affected = glyphs.iter().skip("Contact ".len()).take("PRIVATE".len())
        .map(|g| g.id.clone()).collect();
    let (bytes, report) = replace_value(&doc, affected, "Ada");
    assert_eq!(report.multi_line_units, 1, "{report:?}");
    let result = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    let rebuilt = result.iter().find(|g| g.unicode.as_ref() == "P" && g.fill == title.fill)
        .unwrap();
    assert_eq!(rebuilt.origin.x, title.origin.x);
    assert!((rebuilt.origin.y - (title.origin.y - 12.0)).abs() < 0.01);
    assert!(result.iter().any(|g| g.unicode.as_ref() == "A"));
    assert!(!result.iter().any(|g| g.unicode.as_ref() == "V"));
}

#[test]
fn test_source_clip_does_not_choose_replacement_strategy() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let mut expected = None;
    for secret in ["Al", "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX"] {
        let content = format!("BT /F 10 Tf 1 0 0 1 23 140 Tm ({secret}) Tj ET");
        let doc = page("/F Do", "/XObject << /F 5 0 R >>", vec![stream(
            &format!("/Type /XObject /Subtype /Form /BBox [20 100 120 160] /Resources << {fonts} >>"),
            content.as_bytes(),
        )]);
        let trace = doc.page_trace(0).unwrap();
        assert_eq!(trace.glyphs.iter().any(|g| !g.paint_enabled), secret.len() > 2);
        let affected = trace.glyphs.into_iter().map(|g| g.glyph.id).collect();
        let (bytes, report) = replace_value(&doc, affected, "Ada");
        assert_eq!(report.slots_replaced, 1, "{report:?}");
        assert_eq!(report.selected_glyphs_verified, secret.len());
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "source clipping changed the clean output");
        } else {
            expected = Some(bytes);
        }
    }
}

#[test]
fn test_mixed_request_reflows_supported_and_uses_simple_placement_for_invisible_text() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let doc = page(
        "BT /F 10 Tf 12 TL 1 0 0 1 20 160 Tm (First: XXXX) Tj T* (with a public note) Tj ET          BT /F 10 Tf 1 0 0 1 20 100 Tm (Second: ) Tj 3 Tr (YYYY) Tj 0 Tr (.) Tj ET",
        fonts,
        vec![],
    );
    let glyphs = doc.page_glyphs(0).unwrap();
    let ids = |letter| glyphs.iter().filter(|g| g.unicode.as_ref() == letter)
        .map(|g| g.id.clone()).collect();
    let requests = BTreeMap::from([(0, vec![
        Replacement { affected: ids("X"), fake: "Ada from Willow Park".into() },
        Replacement { affected: ids("Y"), fake: "Eleni".into() },
    ])]);
    let (bytes, report) = doc.replace_glyphs(&requests).unwrap();
    assert_eq!(report.multi_line_units, 1, "{report:?}");
    assert_eq!(report.slots_removed, 0, "{report:?}");
    assert_eq!(report.selected_glyphs_verified, 8);
    assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::RemovalGeometryResidual));
    let output = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    let text: String = output.iter().map(|g| g.unicode.as_ref()).collect();
    assert!(text.contains("First: Ada from Willow Park"));
    assert!(text.contains("Second: ."));
    assert!(text.contains("Eleni"));
    assert!(!text.contains(['X', 'Y']));
}

#[test]
fn test_public_stretch_evidence_recovers_encoded_word_spaces() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> >>";
    let justified = r"[(aaaa\240) -1857 (aaaa\240) -1857 (aaaa\240) -1857 (aaaa)] TJ";
    let contents = format!(
        r"BT /F 10 Tf 14 TL
          1 0 0 1 23 45 Tm {justified}
          1 0 0 1 23 75 Tm {justified}
          1 0 0 1 23 140 Tm (Contact:\240PRIVATE\240today.) Tj ET"
    );
    let doc = page("/F Do", "/XObject << /F 5 0 R >>", vec![stream(
        &format!("/Type /XObject /Subtype /Form /BBox [20 20 180 180] /Resources << {fonts} >>"),
        contents.as_bytes(),
    )]);
    let glyphs = doc.page_glyphs(0).unwrap();
    let affected = glyphs.iter().filter(|g| g.text_matrix.f == 140.0)
        .skip("Contact: ".len()).take("PRIVATE".len()).map(|g| g.id.clone()).collect();
    let (bytes, report) = replace_value(&doc, affected,
        "Ada will answer questions at the public library");
    assert_eq!(report.slots_replaced, 1, "{report:?}");
    assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::ParagraphLineCountDelta), "{report:?}");
    assert!(!report.entries.iter().any(|e| e.kind == ReplacementKind::FakeOverflow), "{report:?}");
    let trace = MayaDocument::from_bytes(bytes).unwrap().page_trace(0).unwrap();
    let first: Vec<_> = trace.glyphs.iter().filter(|g| g.glyph.text_matrix.f == 140.0).collect();
    let right = &first.last().unwrap().glyph;
    assert!((right.rendering_matrix.e + right.advance.x - 180.0).abs() < 0.05);
    let clean: String = trace.glyphs.iter().filter(|g| g.glyph.text_matrix.f > 100.0)
        .map(|g| g.glyph.unicode.as_ref()).collect();
    assert!(clean.contains("Contact: Ada will"));
    assert!(clean.ends_with("today."));
    assert!(!clean.contains(' '));
}

const FALLBACK_TEST_FONT: &str =
    "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /UnknownFixtureFace /FirstChar 65 /LastChar 90 /Widths [600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600 600] >> >>";

#[test]
fn test_replacement_on_rotated_page_uses_pdf_user_space() {
    let doc = page_with_entries("BT /F 12 Tf 1 0 0 1 30 150 Tm (PRIVATE) Tj ET",
        FALLBACK_TEST_FONT, "/Rotate 90", vec![]);
    let glyphs = doc.page_glyphs(0).unwrap();
    let origin = glyphs[0].origin;
    let (bytes, report) = replace_value(&doc, glyphs.into_iter().map(|g| g.id).collect(), "Ada");
    assert_eq!(report.slots_removed, 0);
    let output = MayaDocument::from_bytes(bytes).unwrap();
    assert_eq!(output.page_rotation(0).unwrap(), 90);
    let glyphs = output.page_glyphs(0).unwrap();
    assert_eq!(glyphs.iter().map(|g| g.unicode.as_ref()).collect::<String>(), "Ada");
    assert_eq!(glyphs[0].origin, origin);
}

#[test]
fn test_quarter_turn_replacement_keeps_the_glyph_direction_in_a_form() {
    let doc = page("q 1.5 0 0 1.5 20 10 cm /Form Do Q",
        "/XObject << /Form 5 0 R >>", vec![stream(
            &format!("/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << {FALLBACK_TEST_FONT} >>"),
            b"BT /F 12 Tf 0 1 -1 0 60 20 Tm (PRIVATE) Tj ET")]);
    let glyphs = doc.page_glyphs(0).unwrap();
    let origin = glyphs[0].origin;
    let (bytes, report) = replace_value(&doc, glyphs.into_iter().map(|g| g.id).collect(), "Ada");
    assert_eq!(report.slots_removed, 0);
    let glyphs = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    assert_eq!(glyphs.iter().map(|g| g.unicode.as_ref()).collect::<String>(), "Ada");
    assert_eq!(glyphs[0].origin, origin);
    assert_eq!(glyphs[0].advance.x, 0.0);
    assert!(glyphs[0].advance.y > 0.0);
}

#[test]
fn test_bundled_font_replaces_greek_and_vietnamese() {
    for fake in ["Đặng Thị", "Ελένη"] {
        let doc = page("BT /F 12 Tf 1 0 0 1 30 150 Tm (PRIVATE) Tj ET",
            FALLBACK_TEST_FONT, vec![]);
        let ids = doc.page_glyphs(0).unwrap().into_iter().map(|g| g.id).collect();
        let (bytes, report) = replace_value(&doc, ids, fake);
        assert_eq!(report.slots_removed, 0);
        assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::FontSubstituted));
        let glyphs = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
        assert_eq!(glyphs.iter().map(|g| g.unicode.as_ref()).collect::<String>(), fake);
    }
}

#[test]
fn test_type3_selection_gets_visible_replacement() {
    let font = b"<< /Type /Font /Subtype /Type3 /Name /T3 /FontBBox [0 0 1000 1000] /FontMatrix [.001 0 0 .001 0 0] /FirstChar 65 /LastChar 65 /Widths [600] /CharProcs << /A 6 0 R >> /Encoding << /Type /Encoding /Differences [65 /A] >> /Resources << >> >>";
    let doc = page("0.3 g BT /T3 12 Tf 1 0 0 1 30 150 Tm (A) Tj ET",
        "/Font << /T3 5 0 R >>",
        vec![font.to_vec(), stream("", b"600 0 d0 0 0 400 500 re f")]);
    let glyphs = doc.page_glyphs(0).unwrap();
    let origin = glyphs[0].origin;
    let (bytes, report) = replace_value(&doc, glyphs.into_iter().map(|g| g.id).collect(), "Ada");
    assert_eq!(report.slots_removed, 0);
    assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::SimplePlacement));
    let glyphs = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    assert_eq!(glyphs.iter().map(|g| g.unicode.as_ref()).collect::<String>(), "Ada");
    assert_eq!(glyphs[0].origin, origin);
    assert_eq!(glyphs[0].fill.components.as_slice(), &[0.3]);
}

#[test]
fn test_stack_bytes_ignore_private_wrap_and_keep_public_rule_fixed() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let mut expected = None;
    for (private, follow) in [
        ("(XX) Tj", 152),
        ("(XXXXXXXXXXXXXXXXXX) Tj T* (YYYYYYYYYYYYY) Tj", 140),
    ] {
        let doc = page(
            &format!("20 96 m 180 96 l S BT /F 10 Tf 12 TL
                1 0 0 1 20 168 Tm (Contact: ) Tj {private}
                1 0 0 1 20 {follow} Tm (Public continuation) Tj
                1 0 0 1 20 {} Tm (Further public text) Tj
                1 0 0 1 20 78 Tm (Fixed footer) Tj ET", follow - 16),
            fonts, vec![],
        );
        let ids = doc.page_glyphs(0).unwrap().into_iter()
            .filter(|g| matches!(g.unicode.as_ref(), "X" | "Y")).map(|g| g.id).collect();
        let (bytes, report) = replace_value(&doc, ids, "Ada");
        assert_eq!(report.slots_removed, 0);
        assert!(!report.entries.iter().any(|e| e.kind == ReplacementKind::StackOverflow));
        let output = MayaDocument::from_bytes(bytes.clone()).unwrap().page_trace(0).unwrap();
        assert_eq!(output.geometry[0].bounds, [20.0, 96.0, 180.0, 96.0]);
        let y_at = |ch| output.glyphs.iter().find(|g| g.glyph.unicode.as_ref() == ch)
            .unwrap().glyph.rendering_matrix.f;
        assert_eq!(y_at("P"), 152.0);
        let heights: Vec<_> = output.glyphs.iter().filter(|g| g.glyph.unicode.as_ref() == "F")
            .map(|g| g.glyph.rendering_matrix.f).collect();
        assert_eq!(heights, [136.0, 78.0]);
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "the source wrap affected the stacked PDF");
        } else {
            expected = Some(bytes);
        }
    }
}

#[test]
fn test_annotation_selection_without_form_owner_still_gets_a_fake() {
    let doc = page_with_entries("", "", "/Annots [5 0 R]", vec![
        b"<< /Type /Annot /Subtype /FreeText /Rect [20 120 180 160] /AP << /N 6 0 R >> >>".to_vec(),
        stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 160 40] /Resources << {FALLBACK_TEST_FONT} >>"),
            b"BT /F 12 Tf 1 0 0 1 5 20 Tm (PRIVATE) Tj ET"),
    ]);
    let glyphs = doc.page_glyphs(0).unwrap();
    assert!(!glyphs.is_empty());
    let origin = glyphs[0].origin;
    let (bytes, report) = replace_value(&doc, glyphs.into_iter().map(|g| g.id).collect(), "Ada");
    assert_eq!(report.slots_removed, 0);
    assert!(report.entries.iter().any(|e| e.kind == ReplacementKind::SimplePlacement));
    let glyphs = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    assert_eq!(glyphs.iter().map(|g| g.unicode.as_ref()).collect::<String>(), "Ada");
    assert_eq!(glyphs[0].origin, origin);
}

#[test]
fn test_panel_wrap_recovers_spaces_from_public_shows() {
    let doc = page(
        r"0.9 g 20 40 125 140 re f 0 g BT /F 10 Tf 12 TL
        1 0 0 1 24 168 Tm (Contact: PRIVATE) Tj T* (for details) Tj
        1 0 0 1 24 118 Tm (one\240two\240three) Tj
        1 0 0 1 24 94 Tm (four\240five\240six) Tj ET",
        "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> >>",
        vec![],
    );
    let ids = doc.page_glyphs(0).unwrap().into_iter().skip("Contact: ".len())
        .take("PRIVATE".len()).map(|g| g.id).collect();
    let (bytes, report) = replace_value(&doc, ids, "Aaaaa\u{a0}Bbbbb\u{a0}Ccccc\u{a0}Ddddd");
    assert!(!report.entries.iter().any(|e| e.kind == ReplacementKind::FakeOverflow), "{report:?}");
    let glyphs = MayaDocument::from_bytes(bytes).unwrap().page_glyphs(0).unwrap();
    let origin = |ch| glyphs.iter().find(|g| g.unicode.as_ref() == ch).unwrap().origin;
    assert_eq!(origin("A").y, origin("B").y);
    assert!(origin("D").y > origin("B").y);
}

#[test]
fn test_stack_moves_block_away_from_nearby_bottom_rule() {
    let doc = page(
        "20 132 m 180 132 l S BT /F 10 Tf 12 TL
        1 0 0 1 20 168 Tm (Contact: XX) Tj T* (YY) Tj
        1 0 0 1 20 140 Tm (Public continuation) Tj ET",
        "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>",
        vec![],
    );
    let ids = doc.page_glyphs(0).unwrap().into_iter()
        .filter(|g| matches!(g.unicode.as_ref(), "X" | "Y")).map(|g| g.id).collect();
    let (bytes, report) = replace_value(&doc, ids, "Ada");
    assert!(!report.entries.iter().any(|e| e.kind == ReplacementKind::StackOverflow));
    let output = MayaDocument::from_bytes(bytes).unwrap().page_trace(0).unwrap();
    assert_eq!(output.geometry[0].bounds, [20.0, 132.0, 180.0, 132.0]);
    let next = output.glyphs.iter().find(|g| g.glyph.unicode.as_ref() == "P").unwrap();
    assert_eq!(next.glyph.rendering_matrix.f, 152.0);
}

#[test]
fn test_stack_moves_down_only_when_clean_lines_clear_fixed_rule() {
    let doc = page(
        "20 132 m 180 132 l S BT /F 10 Tf 12 TL
        1 0 0 1 20 168 Tm (XX) Tj
        1 0 0 1 20 152 Tm (Public continuation) Tj ET",
        "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>",
        vec![],
    );
    let ids: Vec<_> = doc.page_glyphs(0).unwrap().into_iter().take(2).map(|g| g.id).collect();
    let word = "W".repeat(14);
    for (count, expected_baseline, overflow) in [(2, 140.0, false), (4, 152.0, true)] {
        let fake = vec![word.as_str(); count].join(" ");
        let (bytes, report) = replace_value(&doc, ids.clone(), &fake);
        assert_eq!(report.entries.iter().any(|e| e.kind == ReplacementKind::StackOverflow), overflow);
        let output = MayaDocument::from_bytes(bytes).unwrap().page_trace(0).unwrap();
        assert_eq!(output.geometry[0].bounds, [20.0, 132.0, 180.0, 132.0]);
        let next = output.glyphs.iter().find(|g| g.glyph.unicode.as_ref() == "P").unwrap();
        assert_eq!(next.glyph.rendering_matrix.f, expected_baseline);
    }
}

#[test]
fn test_stack_bytes_ignore_absolutely_placed_private_wrap() {
    let fonts = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
    let mut expected = None;
    for (private, follow) in [
        ("(XX) Tj", 152),
        ("(XXXXXXXXXXXXXXXXXX) Tj 1 0 0 1 20 156 Tm (YYYYYYYYYYYYY) Tj", 140),
    ] {
        let doc = page(
            &format!("20 96 m 180 96 l S BT /F 10 Tf 12 TL
                1 0 0 1 20 168 Tm (Contact: ) Tj {private}
                1 0 0 1 20 {follow} Tm (Public continuation) Tj
                1 0 0 1 20 {} Tm (Further public text) Tj
                1 0 0 1 20 78 Tm (Fixed footer) Tj ET", follow - 16),
            fonts, vec![],
        );
        let ids = doc.page_glyphs(0).unwrap().into_iter()
            .filter(|g| matches!(g.unicode.as_ref(), "X" | "Y")).map(|g| g.id).collect();
        let (bytes, report) = replace_value(&doc, ids, "Ada");
        assert_eq!(report.slots_removed, 0);
        assert!(!report.entries.iter().any(|e| e.kind == ReplacementKind::StackOverflow));
        let output = MayaDocument::from_bytes(bytes.clone()).unwrap().page_trace(0).unwrap();
        assert_eq!(output.geometry[0].bounds, [20.0, 96.0, 180.0, 96.0]);
        let y_at = |ch| output.glyphs.iter().find(|g| g.glyph.unicode.as_ref() == ch)
            .unwrap().glyph.rendering_matrix.f;
        assert_eq!(y_at("P"), 152.0);
        let heights: Vec<_> = output.glyphs.iter().filter(|g| g.glyph.unicode.as_ref() == "F")
            .map(|g| g.glyph.rendering_matrix.f).collect();
        assert_eq!(heights, [136.0, 78.0]);
        if let Some(expected) = &expected {
            assert!(bytes == *expected, "the source wrap affected the stacked PDF");
        } else {
            expected = Some(bytes);
        }
    }
}

