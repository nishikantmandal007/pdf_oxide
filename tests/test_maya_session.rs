use std::io::Write;

use pdf_oxide::maya::{MayaDocument, MAYA_API_VERSION};
use pdf_oxide::writer::{DocumentBuilder, PageSize};
use pdf_oxide::Error;

fn pdf_with_rotations(rotations: &[i32]) -> Vec<u8> {
    let kids = (3..3 + rotations.len())
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{kids}] /Count {} /MediaBox [10 20 210 320] /Resources <<>> >>",
            rotations.len()
        ),
    ];
    for &rotation in rotations {
        let crop = if rotation == 90 {
            " /CropBox [0 40 190 350]"
        } else {
            ""
        };
        objects.push(format!("<< /Type /Page /Parent 2 0 R /Rotate {rotation}{crop} >>"));
    }

    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    let size = offsets.len() + 1;
    writeln!(pdf, "xref\n0 {size}\n0000000000 65535 f ").unwrap();
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(pdf, "trailer\n<< /Root 1 0 R /Size {size} >>\nstartxref\n{xref}\n%%EOF").unwrap();
    pdf
}

fn encrypted_pdf(user_password: &str) -> Vec<u8> {
    let mut builder = DocumentBuilder::new();
    builder.page(PageSize::Letter);
    builder.to_bytes_encrypted(user_password, "owner password").unwrap()
}

#[test]
fn test_open_from_path_and_bytes() {
    assert_eq!(MAYA_API_VERSION, "1");
    let data = pdf_with_rotations(&[0, 90, 180, 270]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pages.pdf");
    std::fs::write(&path, &data).unwrap();

    for document in [MayaDocument::open(&path).unwrap(), MayaDocument::from_bytes(data).unwrap()] {
        assert!(document.is_pdf());
        assert!(!document.needs_pass());
        assert_eq!(document.page_count().unwrap(), 4);
        assert_eq!(document.generation(), 0);
    }
}

#[test]
fn test_page_boxes_and_rotation() {
    let rotations = [0, 90, 180, 270];
    let document = MayaDocument::from_bytes(pdf_with_rotations(&rotations)).unwrap();
    let media_box = (10.0, 20.0, 210.0, 320.0);
    for (page, rotation) in rotations.into_iter().enumerate() {
        assert_eq!(document.page_rotation(page).unwrap(), rotation);
        assert_eq!(document.page_media_box(page).unwrap(), media_box);
    }
    assert_eq!(document.page_crop_box(0).unwrap(), media_box);
    assert_eq!(document.page_crop_box(1).unwrap(), (10.0, 40.0, 190.0, 320.0));
    assert!(document.page_rotation(4).is_err());
}

#[test]
fn test_encrypted_document_needs_password_until_authenticated() {
    let mut document = MayaDocument::from_bytes(encrypted_pdf("user password")).unwrap();
    assert!(document.needs_pass());
    assert!(!document.authenticate(b"wrong").unwrap());
    assert!(document.needs_pass());
    assert_eq!(document.generation(), 0);

    assert!(document.authenticate(b"user password").unwrap());
    assert!(!document.needs_pass());
    assert_eq!(document.page_count().unwrap(), 1);
    assert_eq!(document.generation(), 1);
}

#[test]
fn test_empty_password_encryption_opens_authenticated() {
    let document = MayaDocument::from_bytes(encrypted_pdf("")).unwrap();
    assert!(!document.needs_pass());
    assert_eq!(document.page_count().unwrap(), 1);
    assert_eq!(document.generation(), 0);
}

#[test]
fn test_open_rejects_non_pdf_bytes() {
    let error = MayaDocument::from_bytes(b"plain text".to_vec()).unwrap_err();
    assert!(matches!(error, Error::InvalidHeader(_)));
}

#[test]
fn test_generation_advances_with_each_successful_edit() {
    let mut document = MayaDocument::from_bytes(pdf_with_rotations(&[0])).unwrap();
    assert_eq!(document.page_count().unwrap(), 1);
    assert_eq!(document.generation(), 0);

    document.replace_bytes(pdf_with_rotations(&[90, 180])).unwrap();
    assert_eq!(document.generation(), 1);
    assert_eq!(document.page_count().unwrap(), 2);
    assert_eq!(document.page_rotation(0).unwrap(), 90);

    assert!(document.replace_bytes(b"plain text".to_vec()).is_err());
    assert_eq!(document.generation(), 1);
    assert_eq!(document.page_rotation(0).unwrap(), 90);

    document.replace_bytes(pdf_with_rotations(&[270])).unwrap();
    assert_eq!(document.generation(), 2);
    assert_eq!(document.page_count().unwrap(), 1);
    assert_eq!(document.page_rotation(0).unwrap(), 270);
}
