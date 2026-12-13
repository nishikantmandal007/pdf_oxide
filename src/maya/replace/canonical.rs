//! Serialize the sanitized graph with IDs determined by its reachable edges.

use std::collections::HashMap;
use std::io::Write;

use crate::object::{Object, ObjectRef};
use crate::writer::ObjectSerializer;
use crate::{Error, PdfDocument, Result};

pub(in crate::maya) fn save(document: &PdfDocument) -> Result<Vec<u8>> {
    let mut trailer = document.trailer().as_dict().cloned()
        .ok_or_else(|| Error::InvalidPdf("replacement trailer is not a dictionary".into()))?;
    trailer.retain(|name, _| matches!(name.as_str(), "Root" | "Info"));

    let mut traversal = Traversal::default();
    traversal.references(&mut trailer)?;
    let serializer = ObjectSerializer::new();
    let (major, minor) = document.version();
    let mut output = format!("%PDF-{major}.{minor}\n").into_bytes();
    output.extend(b"%\xe2\xe3\xcf\xd3\n");
    let mut offsets = Vec::new();
    let mut next = 0;
    while let Some(&reference) = traversal.pending.get(next) {
        let mut object = document.load_object(reference)?;
        traversal.rewrite(&mut object)?;
        offsets.push(output.len());
        let id = traversal.ids[&reference].id;
        output.extend(serializer.serialize_indirect(id, 0, &object));
        next += 1;
    }
    let xref = output.len();
    let size = offsets.len() + 1;
    writeln!(output, "xref\n0 {size}\n0000000000 65535 f ")?;
    for offset in offsets {
        if offset > 9_999_999_999 {
            return Err(Error::InvalidOperation("replacement exceeds the xref table limit".into()));
        }
        writeln!(output, "{offset:010} 00000 n ")?;
    }
    trailer.insert("Size".into(), Object::Integer(size as i64));
    output.extend(b"trailer\n");
    output.extend(serializer.serialize(&Object::Dictionary(trailer)));
    writeln!(output, "\nstartxref\n{xref}\n%%EOF")?;
    Ok(output)
}

#[derive(Default)]
struct Traversal {
    ids: HashMap<ObjectRef, ObjectRef>,
    pending: Vec<ObjectRef>,
}

impl Traversal {
    fn references(&mut self, dictionary: &mut HashMap<String, Object>) -> Result<()> {
        let mut entries: Vec<_> = dictionary.iter_mut().collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (_, value) in entries {
            self.rewrite(value)?;
        }
        Ok(())
    }

    fn rewrite(&mut self, object: &mut Object) -> Result<()> {
        match object {
            Object::Reference(reference) => {
                if let Some(&id) = self.ids.get(reference) {
                    *reference = id;
                } else {
                    let id = u32::try_from(self.pending.len() + 1)
                        .map_err(|_| Error::InvalidOperation("too many replacement objects".into()))?;
                    let rewritten = ObjectRef::new(id, 0);
                    self.ids.insert(*reference, rewritten);
                    self.pending.push(*reference);
                    *reference = rewritten;
                }
            },
            Object::Array(values) => {
                for value in values {
                    self.rewrite(value)?;
                }
            },
            Object::Dictionary(dictionary) | Object::Stream { dict: dictionary, .. } => {
                self.references(dictionary)?;
            },
            _ => {},
        }
        Ok(())
    }
}
