#[path = "common/maya.rs"]
mod fixture;

use pdf_oxide::geometry::Point;
use pdf_oxide::maya::MayaDocument;

fn inherited_boxes_pdf() -> Vec<u8> {
    fixture::pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 4 /Kids [3 0 R] /MediaBox 8 0 R /Resources <<>> >>".to_vec(),
        b"<< /Type /Pages /Parent 2 0 R /Count 4 /Kids [4 0 R 5 0 R 6 0 R 7 0 R] /Rotate 90 /CropBox [30 60 180 270] >>".to_vec(),
        b"<< /Type /Page /Parent 3 0 R /Rotate 0 >>".to_vec(),
        b"<< /Type /Page /Parent 3 0 R >>".to_vec(),
        b"<< /Type /Page /Parent 3 0 R /Rotate 180 >>".to_vec(),
        b"<< /Type /Page /Parent 3 0 R /Rotate -90 >>".to_vec(),
        b"[210 320 10 20]".to_vec(),
    ])
}

#[test]
fn test_inherited_boxes_and_rotated_display_matrices() {
    let doc = MayaDocument::from_bytes(inherited_boxes_pdf()).unwrap();
    // Subtract the crop's left edge and flip against its top, yielding
    // (x - 30, 270 - y). The unrotated crop is 150 x 210. Rotating this
    // clockwise maps (u,v) to (210-v,u), (150-u,210-v), or (v,150-u).
    let expected = [
        ([1., 0., 0., -1., -30., 270.], (0., 0., 150., 210.), (10., 20.)),
        ([0., 1., 1., 0., -60., -30.], (0., 0., 210., 150.), (190., 10.)),
        ([-1., 0., 0., 1., 180., -60.], (0., 0., 150., 210.), (140., 190.)),
        ([0., -1., -1., 0., 270., 180.], (0., 0., 210., 150.), (20., 140.)),
    ];
    for (page, (matrix, rect, (x, y))) in expected.into_iter().enumerate() {
        let geom = doc.page_geometry(page).unwrap();
        let m = doc.page_transform(page).unwrap();
        assert_eq!([m.a, m.b, m.c, m.d, m.e, m.f], matrix, "page {page}");
        assert_eq!(doc.page_rect(page).unwrap(), rect);
        assert_eq!(m.transform_point(40., 250.), Point::new(x, y));
        assert_eq!(geom.page_to_user.transform_point(x, y), Point::new(40., 250.));
        assert_eq!(geom.user_to_media.transform_point(40., 250.), Point::new(30., 70.));
        assert_eq!(geom.media_to_user.transform_point(30., 70.), Point::new(40., 250.));
    }
    assert!(doc.page_rect(4).is_err());
}

#[test]
fn test_quad_keeps_all_four_corners_in_source_order() {
    let doc = MayaDocument::from_bytes(inherited_boxes_pdf()).unwrap();
    let geom = doc.page_geometry(1).unwrap();
    let quad = [(40., 250.), (49., 246.), (39., 239.), (34., 242.)]
        .map(|(x, y)| Point::new(x, y));
    let expected = [(190., 10.), (186., 19.), (179., 9.), (182., 4.)]
        .map(|(x, y)| Point::new(x, y));
    assert_eq!(geom.quad_to_page(quad), expected);
    assert_eq!(geom.quad_to_user(expected), quad);
}

#[test]
fn test_clipped_crop_and_user_unit() {
    let doc = MayaDocument::from_bytes(fixture::pdf(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] /MediaBox [10 20 210 320] /Resources <<>> >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /CropBox [0 60 180 400] /UserUnit 2.5 >>".to_vec(),
    ])).unwrap();
    let geom = doc.page_geometry(0).unwrap();
    assert_eq!(geom.rect, (0., 0., 425., 650.));
    assert_eq!(geom.user_to_page.transform_point(10., 320.), Point::new(0., 0.));
    assert_eq!(geom.user_to_page.transform_point(180., 60.), Point::new(425., 650.));
}
