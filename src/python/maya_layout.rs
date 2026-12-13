use crate::maya::layout::{Alignment, LayoutSlot};
use pyo3::prelude::*;
use pyo3::types::PyDict;

fn alignment<'py>(py: Python<'py>, model: Alignment) -> PyResult<Bound<'py, PyDict>> {
    let entry = PyDict::new(py);
    let kind = match model {
        Alignment::Start => "Start",
        Alignment::End => "End",
        Alignment::Center => "Center",
        Alignment::Decimal { pivot } => {
            entry.set_item("pivot", pivot)?;
            "Decimal"
        },
        Alignment::SplitAnchorAccounting { left_symbol, right_pivot } => {
            entry.set_item("left_symbol", left_symbol)?;
            entry.set_item("right_pivot", right_pivot)?;
            "SplitAnchorAccounting"
        },
        Alignment::Justified => "Justified",
        Alignment::Tab { stop } => {
            entry.set_item("stop", stop)?;
            "Tab"
        },
    };
    entry.set_item("kind", kind)?;
    Ok(entry)
}

pub(super) fn slot<'py>(py: Python<'py>, slot: LayoutSlot) -> PyResult<Bound<'py, PyDict>> {
    let entry = PyDict::new(py);
    entry.set_item("unit", slot.unit.iter().map(ToString::to_string).collect::<Vec<_>>())?;
    entry.set_item("container", slot.container)?;
    entry.set_item("provenance", format!("{:?}", slot.provenance))?;
    entry.set_item("alignment", alignment(py, slot.alignment)?)?;
    let models = slot.competing_models.into_iter().map(|model| alignment(py, model))
        .collect::<PyResult<Vec<_>>>()?;
    entry.set_item("competing_models", models)?;
    entry.set_item("evidence", slot.evidence.iter().map(|row| (row.baseline, row.span))
        .collect::<Vec<_>>())?;
    entry.set_item("padding_left", slot.padding_left)?;
    entry.set_item("padding_right", slot.padding_right)?;
    entry.set_item("baselines", slot.baselines)?;
    entry.set_item("line_pitch", slot.line_pitch)?;
    let style = slot.style.map(|value| -> PyResult<_> {
        let style = PyDict::new(py);
        style.set_item("font_resource", value.font_resource)?;
        style.set_item("font_object", value.font_object.map(|r| (r.id, r.gen)))?;
        style.set_item("size", value.size)?;
        style.set_item("fill_space", value.fill.space)?;
        style.set_item("fill", value.fill.components)?;
        style.set_item("render_mode", value.render_mode)?;
        Ok(style)
    }).transpose()?;
    entry.set_item("style", style)?;
    entry.set_item("risks", slot.risks.iter().map(|risk| format!("{risk:?}")).collect::<Vec<_>>())?;
    entry.set_item("direction", slot.direction)?;
    Ok(entry)
}
