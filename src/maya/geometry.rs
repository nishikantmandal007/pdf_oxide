//! Coordinate transforms for the page geometry contract in [`super`].

use crate::content::Matrix;
use crate::geometry::Point;
use crate::{Error, PdfDocument, Result};

/// Bounds as `(x0, y0, x1, y1)` in the indicated coordinate space.
pub type PageRect = (f32, f32, f32, f32);

/// A quadrilateral with all four corners in caller-supplied order.
pub type Quad = [Point; 4];

/// Transforms and bounds for one page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageGeometry {
    /// PDF user space to the unrotated MediaBox, with a top-left origin.
    pub user_to_media: Matrix,
    /// Inverse of `user_to_media`, from unrotated MediaBox space to PDF user space.
    pub media_to_user: Matrix,
    /// PDF user space to rotated, CropBox-relative Maya page space.
    pub user_to_page: Matrix,
    /// Inverse of `user_to_page`, from Maya page space to PDF user space.
    pub page_to_user: Matrix,
    /// Displayed bounds in Maya page space.
    pub rect: PageRect,
}

impl PageGeometry {
    pub(super) fn read(document: &PdfDocument, page: usize) -> Result<Self> {
        let (media_left, _, _, media_top) = document.get_page_media_box(page)?;
        let (left, bottom, right, top) = document.get_page_visible_box(page)?;
        let rotation = document.get_page_rotation(page)?;
        let page_object = document.get_page(page)?;
        let unit = match page_object.as_dict().and_then(|dict| dict.get("UserUnit")) {
            None => 1.0,
            Some(value) => match document.resolve_object(value)? {
                crate::object::Object::Integer(n) => n as f32,
                crate::object::Object::Real(n) => n as f32,
                _ => return Err(Error::InvalidPdf("Invalid page /UserUnit".into())),
            },
        };
        let width = (right - left) * unit;
        let height = (top - bottom) * unit;
        if [width, height, unit].iter().any(|n| !n.is_finite() || *n <= 0.0) {
            return Err(Error::InvalidPdf("Invalid page dimensions or /UserUnit".into()));
        }

        let user_to_media = matrix([1., 0., 0., -1., -media_left, media_top]);
        let user_to_page = match rotation {
            90 => matrix([0., 1., 1., 0., -bottom, -left]),
            180 => matrix([-1., 0., 0., 1., right, -bottom]),
            270 => matrix([0., -1., -1., 0., top, right]),
            _ => matrix([1., 0., 0., -1., -left, top]),
        }
        .multiply(&Matrix::scaling(unit, unit));
        let (width, height) = if rotation % 180 == 0 { (width, height) } else { (height, width) };
        Ok(Self {
            user_to_media,
            media_to_user: inverse(user_to_media)?,
            user_to_page,
            page_to_user: inverse(user_to_page)?,
            rect: (0.0, 0.0, width, height),
        })
    }

    /// Transform all four PDF user-space corners to Maya page space in input order.
    pub fn quad_to_page(&self, quad: Quad) -> Quad {
        transform_quad(&self.user_to_page, quad)
    }

    /// Transform all four Maya page-space corners to PDF user space in input order.
    pub fn quad_to_user(&self, quad: Quad) -> Quad {
        transform_quad(&self.page_to_user, quad)
    }
}

/// Apply an affine transform to each corner without changing corner order.
pub fn transform_quad(transform: &Matrix, quad: Quad) -> Quad {
    quad.map(|point| transform.transform_point(point.x, point.y))
}

fn matrix([a, b, c, d, e, f]: [f32; 6]) -> Matrix {
    Matrix { a, b, c, d, e, f }
}

fn inverse(m: Matrix) -> Result<Matrix> {
    let [a, b, c, d, e, f] = [m.a, m.b, m.c, m.d, m.e, m.f].map(f64::from);
    let determinant = a * d - b * c;
    let values = [d, -b, -c, a, c * f - d * e, b * e - a * f]
        .map(|value| (value / determinant) as f32);
    if values.iter().any(|v| !v.is_finite()) {
        return Err(Error::InvalidPdf("Invalid page transform".into()));
    }
    Ok(matrix(values))
}
