#[path = "common/maya.rs"]
mod fixture;

use pdf_oxide::maya::glyphs::GlyphId;
use pdf_oxide::maya::layout::{Alignment, ContainerProvenance, LayoutSlot, LeakAudit};
use pdf_oxide::maya::MayaDocument;

const FONT: &str = "/Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>";
const VARIANTS: [(&str, usize); 5] = [
    ("Jo", 1),
    ("Christopher", 3),
    ("iiii", 1),
    ("WWWW", 3),
    ("Christopher", 1),
];

fn stream(entries: &str, content: &str) -> Vec<u8> {
    format!("<< /Length {} {entries} >>\nstream\n{content}\nendstream", content.len()).into_bytes()
}

fn document(content: &str, catalog: &str, page: &str, extra: Vec<Vec<u8>>) -> MayaDocument {
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>").into_bytes(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [0 0 300 300] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << {FONT} >> {page} >>").into_bytes(),
        stream("", content),
    ];
    objects.extend(extra);
    MayaDocument::from_bytes(fixture::pdf(&objects)).unwrap()
}

fn text(x: f32, y: f32, value: &str) -> String {
    format!("BT /F 10 Tf 1 0 0 1 {x} {y} Tm ({value}) Tj ET\n")
}

fn secret(x: f32, y: f32, value: &str, spans: usize) -> String {
    let cut = if spans == 3 { value.len() / 3 } else { 0 };
    let show = if cut == 0 {
        format!("/Span BMC ({value}) Tj EMC")
    } else {
        format!("/Span BMC ({}) Tj EMC /Span BMC ({}) Tj EMC /Span BMC ({}) Tj EMC", &value[..cut], &value[cut..cut * 2], &value[cut * 2..])
    };
    format!("q BT /F 7 Tf 80 Tz 1 0 0 1 {x} {y} Tm {show} ET Q\n")
}

fn verify(
    selected: impl Fn(&MayaDocument, &str) -> Vec<GlyphId>,
    make: impl Fn(&str, usize) -> MayaDocument,
) -> Vec<LayoutSlot> {
    let mut expected: Option<Vec<LayoutSlot>> = None;
    for (value, spans) in VARIANTS {
        let doc = make(value, spans);
        let affected = selected(&doc, value);
        assert!(!affected.is_empty());
        let mut slots = doc.layout_slots(0, &affected).unwrap();
        assert!(!slots.is_empty());
        assert!(affected.iter().all(|id| slots.iter().any(|s| s.unit.contains(id))));
        let mut reversed = affected;
        reversed.reverse();
        reversed.push(reversed[0].clone());
        assert_eq!(slots, doc.layout_slots(0, &reversed).unwrap());
        for slot in &mut slots {
            slot.unit.clear();
        }
        if let Some(expected) = &expected {
            for (slot, expected) in slots.iter().zip(expected) {
                assert_eq!(slot.risks, expected.risks, "risks for {value}");
            }
            assert_eq!(&slots, expected);
        } else {
            expected = Some(slots);
        }
    }
    expected.unwrap()
}

fn select_at(doc: &MayaDocument, x: f32, y: f32) -> Vec<GlyphId> {
    doc.page_trace(0).unwrap().glyphs.into_iter().filter(|g| {
        let m = g.glyph.rendering_matrix;
        m.e >= x && (m.f - y).abs() < 0.01
    }).map(|g| g.glyph.id).collect()
}

fn filled_table_content(value: &str, spans: usize, all_pii: bool) -> String {
    let mut content = String::from("0.8 g\n");
    for bottom in [100, 120, 140, 160] {
        content.push_str(&format!("20 {bottom} 105 20 re f* 125 {bottom} 105 20 re f*\n"));
    }
    content.push_str("0 g\n");
    for (i, word) in ["A", "Three", "Longer noun", "Four"].iter().enumerate() {
        let y = 107.0 + i as f32 * 20.0;
        content.push_str(&text(23.0, y, word));
        if all_pii || i == 0 {
            content.push_str(&secret(128.0, y, value, spans));
        } else {
            content.push_str(&text(128.0, y, word));
        }
    }
    content
}

fn filled_table(value: &str, spans: usize, all_pii: bool) -> MayaDocument {
    document(&filled_table_content(value, spans, all_pii), "", "", vec![])
}

#[test]
fn test_filled_cell_layout_is_independent_of_secret_width_and_span_count() {
    let slots = verify(|doc, _| select_at(doc, 125.0, 107.0), |value, spans| filled_table(value, spans, false));
    let slot = &slots[0];
    assert_eq!(slots.len(), 1);
    assert_eq!(slot.provenance, ContainerProvenance::FilledCell);
    assert_eq!(slot.container, [125.0, 230.0, 120.0, 100.0]);
    assert_eq!(slot.competing_models, [Alignment::Start]);
    assert_eq!(slot.baselines, [107.0]);
    assert!(slot.risks.is_empty());
    assert_eq!(slot.style.as_ref().unwrap().size, 10.0);
}

#[test]
fn test_all_pii_column_gets_padding_from_public_column() {
    let slots = verify(
        |doc, _| [107.0, 127.0, 147.0, 167.0].into_iter().flat_map(|y| select_at(doc, 125.0, y)).collect(),
        |value, spans| filled_table(value, spans, true),
    );
    assert_eq!(slots.len(), 4);
    for slot in slots {
        assert_eq!((slot.padding_left, slot.padding_right), (3.0, 3.0));
        assert_eq!(slot.style.unwrap().size, 10.0);
        assert!(slot.competing_models.is_empty());
        assert_eq!(slot.risks, [LeakAudit::AmbiguousAlignment]);
    }
}

#[test]
fn test_stroke_grid_merges_rules_and_uses_inner_edges() {
    let slots = verify(|doc, _| select_at(doc, 65.0, 107.0), |value, spans| {
        let mut content = String::from("2 w\n");
        for y in [100, 120, 140, 160, 180] {
            content.push_str(&format!("20 {y} m 70 {y} l S 70 {y} m 170 {y} l S\n"));
        }
        for x in [20, 65, 170] {
            content.push_str(&format!("{x} 100 m {x} 139.98 l S {x} 140 m {x} 180 l S\n"));
        }
        content.push_str(&secret(69.0, 107.0, value, spans));
        for (i, word) in ["A", "Three", "Longer noun"].iter().enumerate() {
            content.push_str(&text(69.0, 127.0 + i as f32 * 20.0, word));
        }
        document(&content, "", "", vec![])
    });
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].provenance, ContainerProvenance::StrokedGridCell);
    assert_eq!(slots[0].container, [66.0, 169.0, 119.0, 101.0]);
    assert_eq!(slots[0].competing_models, [Alignment::Start]);
}

#[test]
fn test_unboxed_rails_use_three_width_diverse_public_rows() {
    let slots = verify(|doc, _| select_at(doc, 90.0, 107.0), |value, spans| {
        let mut content = "20 95 m 210 95 l S 20 175 m 210 175 l S\n".to_string();
        content.push_str(&text(25.0, 107.0, "Row"));
        content.push_str(&secret(100.0, 107.0, value, spans));
        for (i, word) in ["A", "Three", "Longer noun"].iter().enumerate() {
            let y = 122.0 + i as f32 * 15.0;
            content.push_str(&text(25.0, y, word));
            content.push_str(&text(100.0, y, word));
        }
        document(&content, "", "", vec![])
    });
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].provenance, ContainerProvenance::PublicRowRail);
    assert_eq!(slots[0].container[0], 100.0);
    assert_eq!(slots[0].evidence.len(), 3);
    assert_eq!(slots[0].alignment, Alignment::Start);
}

#[test]
fn test_wrapped_prose_replaces_the_entire_paragraph() {
    let slots = verify(|doc, _| select_at(doc, 70.0, 210.0), |value, spans| {
        let tail = if value.len() > 4 { "public tail ends here." } else { "ends here." };
        let mut content = text(35.0, 255.0, "Separate public paragraph.");
        content.push_str(&text(35.0, 242.0, "Public continuation."));
        content.push_str(&text(35.0, 210.0, "Hello"));
        content.push_str(&secret(70.0, 210.0, value, spans));
        content.push_str(&text(35.0, 197.0, tail));
        let doc = document(&content, "", "", vec![]);
        let ids = select_at(&doc, 70.0, 210.0);
        let slots = doc.layout_slots(0, &ids).unwrap();
        let tail_ids = select_at(&doc, 35.0, 197.0);
        assert!(!tail_ids.is_empty());
        assert!(tail_ids.iter().all(|id| slots[0].unit.contains(id)));
        doc
    });
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].provenance, ContainerProvenance::PageMargin);
    assert!(slots[0].risks.contains(&LeakAudit::ParagraphLineCountDelta));
    assert_eq!(slots[0].style.as_ref().unwrap().size, 10.0);
}

#[test]
fn test_accounting_recovers_separate_public_anchors() {
    let slots = verify(|doc, _| select_at(doc, 70.0, 107.0), |value, spans| {
        let mut content = String::new();
        for y in [100, 120, 140, 160] {
            content.push_str(&format!("20 {y} 120 20 re f\n"));
        }
        content.push_str(&text(24.0, 107.0, "$"));
        content.push_str(&secret(80.0, 107.0, value, spans));
        for (i, value) in ["12.3", "1,234.56", "456.789"].iter().enumerate() {
            let y = 127.0 + i as f32 * 20.0;
            let width: f32 = value.bytes().map(|b| if b.is_ascii_digit() { 5.56 } else { 2.78 }).sum();
            content.push_str(&text(24.0, y, "$"));
            content.push_str(&text(136.0 - width, y, value));
        }
        let doc = document(&content, "", "", vec![]);
        let ids = select_at(&doc, 70.0, 107.0);
        let slots = doc.layout_slots(0, &ids).unwrap();
        assert!(slots[0].unit.contains(&select_at(&doc, 24.0, 107.0)[0]));
        doc
    });
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].competing_models, [Alignment::SplitAnchorAccounting { left_symbol: 24.0, right_pivot: 136.0 }], "{:?}", slots[0]);
}

#[test]
fn test_acroform_uses_widget_rectangle_quadding_and_default_appearance() {
    let slots = verify(|doc, _| doc.page_glyphs(0).unwrap().into_iter().map(|g| g.id).collect(), |value, spans| {
        document("", "/AcroForm << /Fields [5 0 R] >>", "/Annots [5 0 R]", vec![
            b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (Field) /Q 2 /DA (/F 0 Tf .25 g) /Rect [20 60 150 90] /AP << /N 6 0 R >> >>".to_vec(),
            stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 130 30] /Resources << {FONT} >>"),
                &secret(33.0, 10.0, value, spans)),
        ])
    });
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].provenance, ContainerProvenance::AcroForm);
    assert_eq!(slots[0].container, [20.0, 150.0, 90.0, 60.0]);
    assert_eq!(slots[0].competing_models, [Alignment::End]);
    assert_eq!(slots[0].style.as_ref().unwrap().size, 0.0);
}

#[test]
fn test_stale_glyph_ids_and_invalid_pages_return_errors() {
    let doc = filled_table("Jo", 1, false);
    let mut ids = select_at(&doc, 125.0, 107.0);
    ids[0].operator = usize::MAX;
    assert!(doc.layout_slots(0, &ids).is_err());
    assert!(doc.layout_slots(1, &[]).is_err());
}

#[test]
fn test_wrapped_cell_gets_baselines_from_public_cells() {
    let slots = verify(
        |doc, _| select_at(doc, 30.0, 90.0),
        |value, spans| {
            let mut content = String::from("20 60 140 40 re f 20 100 140 40 re f 20 140 140 40 re f\n");
            content.push_str(&secret(30.0, 90.0, value, spans));
            if value.len() > 4 {
                content.push_str(&text(30.0, 79.0, "Wrapped remainder"));
                content.push_str(&text(30.0, 68.0, "Last line"));
            } else {
                content.push_str(&text(30.0, 79.0, "Wrapped remainder Last line"));
            }
            content.push_str(&text(30.0, 130.0, "Public long line"));
            content.push_str(&text(30.0, 119.0, "Public ending"));
            content.push_str(&text(30.0, 170.0, "Public first line"));
            content.push_str(&text(30.0, 159.0, "Public ending"));
            let doc = document(&content, "", "", vec![]);
            let slots = doc.layout_slots(0, &select_at(&doc, 30.0, 90.0)).unwrap();
            assert!(select_at(&doc, 30.0, 79.0).iter().all(|id| slots[0].unit.contains(id)));
            doc
        },
    );
    assert_eq!(slots[0].baselines, [90.0, 79.0]);
    assert_eq!(slots[0].line_pitch, Some(11.0));
    assert!(slots[0].risks.contains(&LeakAudit::ParagraphLineCountDelta));
}

#[test]
fn test_rectangular_clip_intersection_retains_its_provenance() {
    let doc = document(
        &format!("q 40 40 120 50 re W n 50 30 80 60 re W* n {} Q", text(55.0, 60.0, "Clipped")),
        "", "", vec![],
    );
    let ids = select_at(&doc, 55.0, 60.0);
    let slots = doc.layout_slots(0, &ids).unwrap();
    assert_eq!(slots[0].container, [50.0, 130.0, 90.0, 40.0]);
    assert_eq!(slots[0].provenance, ContainerProvenance::Clip);
    assert_eq!(
        slots[0].risks,
        [LeakAudit::NoIndependentContainer, LeakAudit::AmbiguousAlignment]
    );
}

#[test]
fn test_stroked_face_ignores_dangling_rules_inside_merged_cell() {
    let doc = document(
        &format!("1 w 20 80 140 40 re S 20 100 m 160 100 l S 90 80 m 90 106 l S {}",
            text(30.0, 108.0, "Inside merged cell")),
        "", "", vec![],
    );
    let ids = select_at(&doc, 30.0, 108.0);
    let slots = doc.layout_slots(0, &ids).unwrap();
    assert_eq!(slots[0].container, [20.5, 159.5, 119.5, 100.5]);
    assert_eq!(slots[0].provenance, ContainerProvenance::StrokedGridCell);
}

#[test]
fn test_autofit_uses_public_column_width_and_text_state() {
    for public in [
        text(23.0, 127.0, "WWWWWWWWWWi"),
        String::from("BT /F 10 Tf 23 127 Td (A) Tj 80 Tz (B) Tj ET\n"),
        String::from("BT /F 10 Tf 23 127 Td (A) Tj /F 9 Tf (B) Tj ET\n"),
    ] {
        let slots = verify(
            |doc, _| select_at(doc, 20.0, 107.0),
            |value, spans| {
                let mut content = String::from("20 100 100 20 re f 20 120 100 20 re f 20 140 100 20 re f\n");
                content.push_str(&secret(23.0, 107.0, value, spans));
                content.push_str(&public);
                content.push_str(&text(23.0, 147.0, "Short"));
                document(&content, "", "", vec![])
            },
        );
        assert!(slots[0].risks.contains(&LeakAudit::PossibleAutofitColumn));
    }
}

#[test]
fn test_right_neighbor_requires_public_baseline_and_no_intervening_edge() {
    for (neighbor_y, separate_clip, expected) in [(90.0, false, true), (87.0, false, false), (90.0, true, false)] {
        let slots = verify(
            |doc, _| doc.page_glyphs(0).unwrap().into_iter()
                .filter(|g| g.rendering_matrix.f == 90.0 && g.rendering_matrix.e < 100.0)
                .map(|g| g.id).collect(),
            |value, spans| {
                let mut content = String::from("q 20 60 190 40 re W n\n");
                content.push_str(&secret(30.0, 90.0, value, spans));
                content.push_str("Q\n");
                if separate_clip {
                    content.push_str("q 100 60 30 40 re W n\n");
                }
                content.push_str(&text(105.0, neighbor_y, "Right"));
                if separate_clip {
                    content.push_str("Q\n");
                }
                content.push_str(&text(30.0, 140.0, "Public style"));
                document(&content, "", "", vec![])
            },
        );
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].baselines, [90.0]);
        assert_eq!(slots[0].risks.contains(&LeakAudit::UnboxedRightNeighbor), expected);
        assert_eq!(slots[0].risks.contains(&LeakAudit::MultiStopTabJump), expected);
    }
}

#[test]
fn test_off_crop_glyphs_are_removable_and_excluded_from_public_layout() {
    let public = text(35.0, 180.0, "Public row");
    let selected = text(35.0, 100.0, "Selected");
    let page = "/CropBox [20 20 250 200] /Rotate 90";
    let control = document(&format!("{public}{selected}"), "", page, vec![]);
    let doc = document(
        &format!("{public}{selected}{}{}", text(260.0, 180.0, "Right"), text(35.0, -1887.0, "Below")),
        "", page, vec![],
    );
    let ids = select_at(&doc, 35.0, 100.0);
    assert_eq!(doc.layout_slots(0, &ids).unwrap(), control.layout_slots(0, &ids).unwrap());

    let trace = doc.page_trace(0).unwrap();
    let glyphs = doc.page_glyphs(0).unwrap();
    let hidden: Vec<_> = glyphs.iter().filter(|g| g.rendering_matrix.e >= 260.0 || g.rendering_matrix.f < 20.0)
        .map(|g| g.id.clone()).collect();
    assert_eq!(hidden.len(), 10);
    for (glyph, trace) in glyphs.iter().zip(&trace.glyphs) {
        assert_eq!(glyph.visible, !hidden.contains(&glyph.id));
        assert_eq!(trace.glyph.visible, glyph.visible);
        assert_eq!(trace.paint_enabled, glyph.visible);
    }
    let bytes = doc.remove_glyphs(&std::collections::BTreeMap::from([(0, hidden)])).unwrap();
    let output = MayaDocument::from_bytes(bytes).unwrap();
    let remaining: String = output.page_glyphs(0).unwrap().iter().map(|g| g.unicode.as_ref()).collect();
    assert_eq!(remaining, "Public rowSelected");
}

#[test]
fn test_public_gutter_separates_page_columns_and_wide_frames() {
    for frame in ["", "1 w 10 30 280 230 re S\n", "q 10 30 280 230 re W n\n"] {
        let slots = verify(
            |doc, _| select_at(doc, 180.0, 105.0),
            |value, spans| {
                let mut content = frame.to_string();
                for (y, label) in [(180.0, "First"), (155.0, "Second row"), (130.0, "Third")] {
                    content.push_str(&text(25.0, y, "Public left column"));
                    content.push_str(&text(185.0, y, label));
                }
                content.push_str(&secret(185.0, 105.0, value, spans));
                if frame.starts_with('q') {
                    content.push_str("Q\n");
                }
                document(&content, "", "", vec![])
            },
        );
        assert_eq!(slots.len(), 1);
        let slot = &slots[0];
        assert!(slot.container[0] > 100.0 && slot.container[0] <= 185.0, "{slot:?}");
        assert!((slot.container[0] + slot.padding_left - 185.0).abs() <= 0.5, "{slot:?}");
        assert!(slot.evidence.iter().all(|row| row.span[0] > 180.0));
    }
}

#[test]
fn test_single_public_row_does_not_establish_alignment() {
    let mut content = String::from("20 100 100 20 re f 20 120 100 20 re f\n");
    content.push_str(&text(23.0, 107.0, "Selected"));
    content.push_str(&text(23.0, 127.0, "Public"));
    let doc = document(&content, "", "", vec![]);
    let slots = doc.layout_slots(0, &select_at(&doc, 20.0, 107.0)).unwrap();
    assert!(slots[0].risks.contains(&LeakAudit::AmbiguousAlignment));
    assert!(slots[0].competing_models.is_empty());
}

#[test]
fn test_right_and_center_anchors_come_from_public_frame_rows() {
    for (alignment, anchor) in [(Alignment::End, 238.0), (Alignment::Center, 205.0)] {
        let slots = verify(
            |doc, _| select_at(doc, 175.0, 105.0),
            |value, spans| {
                let mut content = String::from("q 10 30 280 230 re W n\n");
                for (y, label) in [(175.0, "11"), (150.0, "11111"), (125.0, "11111111")] {
                    let width = 5.56 * label.len() as f32;
                    let x = anchor - if alignment == Alignment::End { width } else { width / 2.0 };
                    content.push_str(&text(x, y, label));
                }
                content.push_str(&secret(190.0, 105.0, value, spans));
                content.push_str("Q\n");
                document(&content, "", "", vec![])
            },
        );
        assert_eq!(slots.len(), 1);
        let slot = &slots[0];
        assert_eq!(slot.alignment, alignment);
        let left = slot.container[0] + slot.padding_left;
        let right = slot.container[1] - slot.padding_right;
        let predicted = if alignment == Alignment::End { right } else { (left + right) / 2.0 };
        assert!((predicted - anchor).abs() <= 0.25, "{slot:?}");
        assert_eq!(slot.evidence.len(), 3);
    }
}

#[test]
fn test_private_glyph_extent_does_not_route_a_wide_frame_slot() {
    let slots = verify(
        |doc, _| select_at(doc, 105.0, 105.0),
        |value, spans| {
            let mut content = String::from("1 w 10 30 280 230 re S\n");
            for (y, label) in [(180.0, "First"), (155.0, "Second row"), (130.0, "Third")] {
                content.push_str(&text(110.0, y, label));
                content.push_str(&text(243.0, y, "Other"));
            }
            content.push_str(&secret(110.0, 105.0, value, spans).replace("80 Tz", "450 Tz"));
            document(&content, "", "", vec![])
        },
    );
    assert_eq!(slots.len(), 1);
    let slot = &slots[0];
    assert!(slot.container[1] < 243.0, "{slot:?}");
    assert_eq!(slot.alignment, Alignment::Start);
}

#[test]
fn test_surviving_show_string_routes_a_word_after_public_spacing() {
    let mut content = String::new();
    for (y, label) in [(180.0, "First"), (155.0, "Second row"), (130.0, "Third")] {
        content.push_str(&text(25.0, y, "Left column"));
        content.push_str(&text(170.0, y, label));
    }
    content.push_str("BT /F 10 Tf 135 Tw 25 105 Td (A secret!) Tj ET\n");
    let doc = document(&content, "", "", vec![]);
    let affected: Vec<_> = doc.page_glyphs(0).unwrap().into_iter()
        .filter(|g| g.line_matrix.f == 105.0 && (2..8).contains(&g.id.offset))
        .map(|g| g.id)
        .collect();
    assert_eq!(affected.len(), 6);
    let slots = doc.layout_slots(0, &affected).unwrap();
    assert_eq!(slots.len(), 1);
    assert!(slots[0].container[0] > 100.0, "{:?}", slots[0]);
}

#[test]
fn test_public_suffix_after_a_secret_follows_the_entry_pen() {
    let slots = verify(
        |doc, _| doc.page_trace(0).unwrap().glyphs.into_iter()
            .filter(|g| g.marked_content.is_some() && (g.glyph.rendering_matrix.f - 105.0).abs() < 0.01)
            .map(|g| g.glyph.id).collect(),
        |value, spans| {
            let mut content = String::new();
            for (y, label) in [(180.0, "First"), (155.0, "Second row"), (130.0, "Third")] {
                content.push_str(&text(25.0, y, "Left words"));
                content.push_str(&text(150.0, y, label));
            }
            content.push_str(&secret(80.0, 105.0, value, spans).replace(" ET Q", " ( tail words) Tj ET Q"));
            document(&content, "", "", vec![])
        },
    );
    assert_eq!(slots.len(), 1);
    assert!(slots[0].container[1] < 150.0, "{:?}", slots[0]);
}

#[test]
fn test_wrapped_tail_lines_never_join_or_feed_the_following_paragraph() {
    let slots = verify(|doc, _| select_at(doc, 40.0, 80.0), |value, _| {
        let mut content = format!("BT /F 10 Tf 1 0 0 1 40 80 Tm ({value}) Tj ET\n");
        if value.len() > 4 {
            content.push_str(&text(40.0, 68.0, "public"));
            content.push_str(&text(40.0, 56.0, "end"));
        } else {
            content.push_str(&text(40.0, 68.0, "public end"));
        }
        content.push_str(&text(40.0, 44.0, "foo"));
        content.push_str(&text(40.0, 32.0, "bar"));
        document(&content, "", "", vec![])
    });
    assert_eq!(slots.len(), 1);
    assert!(slots[0].evidence.is_empty(), "{:?}", slots[0]);
}

#[test]
fn test_a_prefix_centred_with_the_secret_never_pins_the_start() {
    for value in ["Jo", "Christopher"] {
        let width = 9.45 + if value == "Jo" { 10.56 } else { 51.68 };
        let x = 120.0 - width / 2.0;
        let doc = document(&format!("BT /F 10 Tf 1 0 0 1 {x} 100 Tm (A ) Tj ({value}) Tj ET\n"), "", "", vec![]);
        let slots = doc.layout_slots(0, &select_at(&doc, x + 9.0, 100.0)).unwrap();
        assert_eq!(slots.len(), 1);
        assert!(slots[0].risks.contains(&LeakAudit::AmbiguousAlignment), "{value}: {:?}", slots[0]);
    }
}

#[test]
fn test_merged_rows_do_not_inherit_a_table_start_lock_without_public_peers() {
    let slots = verify(
        |doc, _| [167.0, 187.0].into_iter().flat_map(|y| select_at(doc, 90.0, y)).collect(),
        |value, spans| {
            let mut content = String::from("20 160 200 20 re f 20 180 200 20 re f\n");
            for (y, word) in [(107.0, "Short"), (127.0, "Public entry"), (147.0, "Longer public entry")] {
                content.push_str(&format!("20 {} 100 20 re f 120 {} 100 20 re f\n", y - 7.0, y - 7.0));
                content.push_str(&text(24.0, y, word));
                content.push_str(&text(124.0, y, word));
            }
            for y in [167.0, 187.0] {
                content.push_str(&secret(92.0, y, value, spans));
            }
            document(&content, "", "", vec![])
        },
    );
    assert_eq!(slots.len(), 2);
    for slot in slots {
        assert_eq!(slot.provenance, ContainerProvenance::FilledCell);
        assert!(slot.evidence.is_empty());
        assert!(slot.risks.contains(&LeakAudit::AmbiguousAlignment), "{slot:?}");
    }
}

#[test]
fn test_filled_cell_and_midline_prose_layout_scale_together() {
    let mut content = filled_table_content("Selected", 1, false);
    content.push_str(&text(35.0, 228.0, "Previous paragraph."));
    content.push_str("BT /F 10 Tf 35 211 Td (Public ) Tj /Span BMC (private) Tj EMC ( tail.) Tj ET\n");
    content.push_str(&text(35.0, 198.0, "Public continuation."));
    let layout = |scale: f32| {
        let size = 300.0 * scale;
        let content = format!("q {scale} 0 0 {scale} 0 0 cm\n{content}Q");
        let doc = document(&content, "", &format!("/MediaBox [0 0 {size} {size}]"), vec![]);
        let ids = doc.page_trace(0).unwrap().glyphs.into_iter()
            .filter(|g| g.marked_content.is_some()).map(|g| g.glyph.id).collect::<Vec<_>>();
        assert_eq!(ids.len(), 15);
        doc.layout_slots(0, &ids).unwrap()
    };
    let expected = layout(1.0);
    assert_eq!(expected.len(), 2);
    assert_eq!(expected[0].provenance, ContainerProvenance::FilledCell);
    assert_eq!(expected[1].provenance, ContainerProvenance::PageMargin);
    for scale in [0.3, 3.0] {
        let actual = layout(scale);
        assert_eq!(actual.len(), expected.len(), "scale {scale}");
        let close = |actual: f32, expected: f32| {
            assert!((actual / scale - expected).abs() <= 0.26,
                "scale {scale}: {actual} / {scale} differs from {expected}");
        };
        for (slot, reference) in actual.iter().zip(&expected) {
            assert_eq!(slot.unit, reference.unit, "scale {scale}");
            assert_eq!(slot.provenance, reference.provenance, "scale {scale}");
            assert_eq!(slot.alignment, reference.alignment, "scale {scale}");
            assert_eq!(slot.competing_models, reference.competing_models, "scale {scale}");
            assert_eq!(slot.risks, reference.risks, "scale {scale}");
            assert_eq!(slot.baselines.len(), reference.baselines.len(), "scale {scale}");
            assert_eq!(slot.evidence.len(), reference.evidence.len(), "scale {scale}");
            for (&actual, &expected) in slot.container.iter().zip(&reference.container)
                .chain(slot.baselines.iter().zip(&reference.baselines))
            {
                close(actual, expected);
            }
            for (actual, expected) in slot.evidence.iter().zip(&reference.evidence) {
                close(actual.baseline, expected.baseline);
                close(actual.span[0], expected.span[0]);
                close(actual.span[1], expected.span[1]);
            }
            close(slot.padding_left, reference.padding_left);
            close(slot.padding_right, reference.padding_right);
            assert_eq!(slot.line_pitch.is_some(), reference.line_pitch.is_some());
            if let (Some(actual), Some(expected)) = (slot.line_pitch, reference.line_pitch) {
                close(actual, expected);
            }
        }
    }
}

#[test]
fn test_short_public_cells_do_not_certify_alignment_in_a_tall_cell() {
    let slots = verify(
        |doc, _| select_at(doc, 45.0, 117.0),
        |value, spans| {
            let mut content = String::from("20 80 120 60 re f\n");
            for (bottom, word) in [(140, "Short"), (160, "Longer entry"), (180, "Another entry")] {
                content.push_str(&format!("20 {bottom} 120 20 re f\n"));
                content.push_str(&text(23.0, bottom as f32 + 7.0, word));
            }
            content.push_str(&secret(48.0, 117.0, value, spans));
            document(&content, "", "", vec![])
        },
    );
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].competing_models, [Alignment::Start]);
    assert_eq!(slots[0].evidence.len(), 3);
    assert!(slots[0].risks.contains(&LeakAudit::AmbiguousAlignment));
}

#[test]
fn test_prefixes_in_one_cell_do_not_certify_each_others_start() {
    let slots = verify(
        |doc, _| doc.page_trace(0).unwrap().glyphs.into_iter()
            .filter(|g| g.marked_content.is_some()).map(|g| g.glyph.id).collect(),
        |value, _| {
            let mut content = String::from("20 80 120 130 re f 20 210 120 20 re f\n");
            for y in [150, 115, 85] {
                content.push_str(&format!(
                    "BT /F 10 Tf 23 {y} Td (Prefix ) Tj /Span BMC ({value}) Tj EMC ET\n"
                ));
            }
            // Public column gutters make the wide cell use paragraph units.
            for y in [190.0, 175.0] {
                content.push_str(&text(23.0, y, "Short"));
                content.push_str(&text(110.0, y, "Right"));
            }
            content.push_str(&text(23.0, 169.0, "Public text across it"));
            document(&content, "", "", vec![])
        },
    );
    assert_eq!(slots.len(), 3);
    for slot in slots {
        assert_eq!(slot.container, [20.0, 140.0, 210.0, 80.0]);
        assert!(slot.risks.contains(&LeakAudit::AmbiguousAlignment));
    }
}

#[test]
fn test_first_pens_confirm_public_table_padding_for_a_selected_column() {
    let slots = verify(
        |doc, _| [107.0, 127.0, 147.0].into_iter().flat_map(|y| select_at(doc, 180.0, y)).collect(),
        |value, spans| {
            let mut content = String::new();
            for (bottom, word) in [(100, "Short"), (120, "Longer entry"), (140, "Another entry")] {
                for left in [20, 100, 180] {
                    content.push_str(&format!("{left} {bottom} 80 20 re f\n"));
                }
                let y = bottom as f32 + 7.0;
                content.push_str(&text(23.0, y, word));
                content.push_str(&text(103.0, y, word));
                content.push_str(&secret(183.0, y, value, spans));
            }
            document(&content, "", "", vec![])
        },
    );
    assert_eq!(slots.len(), 3);
    for slot in slots {
        assert_eq!(slot.alignment, Alignment::Start);
        assert!(slot.evidence.is_empty());
        assert_eq!(slot.padding_left, 3.0);
        assert!(slot.risks.is_empty());
    }
}
