use std::time::{Duration, Instant};

use pdf_oxide::maya::MayaDocument;

fn main() {
    let mut open = Duration::ZERO;
    let mut content = Duration::ZERO;
    let mut glyphs = Duration::ZERO;
    let (mut pages, mut count) = (0usize, 0usize);
    for path in std::env::args().skip(1) {
        let started = Instant::now();
        let doc = MayaDocument::from_bytes(std::fs::read(&path).unwrap()).unwrap();
        open += started.elapsed();
        for page in 0..doc.page_count().unwrap() {
            let started = Instant::now();
            doc.page_content(page).unwrap();
            content += started.elapsed();
            let started = Instant::now();
            count += doc.page_glyphs(page).unwrap().len();
            glyphs += started.elapsed();
            pages += 1;
        }
    }
    println!("pages {pages} glyphs {count}");
    println!("open {open:?}  page_content {content:?}  page_glyphs (content+walk) {glyphs:?}");
}
