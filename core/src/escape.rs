use pyo3::exceptions::{PyAttributeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBool, PyInt, PyIterator, PyList, PyString, PyTuple, PyType};

use crate::utils::is_iterable_value;

static SAFE_CLASS: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static MARKUP_CLASS: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static STR_NEW: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static SAFE_EMPTY: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

const ESCAPE_TABLE: [u8; 256] = {
    let mut table = [0_u8; 256];
    table[b'&' as usize] = 1;
    table[b'<' as usize] = 2;
    table[b'>' as usize] = 3;
    table[b'"' as usize] = 4;
    table[b'\'' as usize] = 5;
    table
};

pub fn set_safe_class(py: Python<'_>, safe_class: Py<PyAny>) -> PyResult<()> {
    let str_new = py.get_type::<PyString>().getattr("__new__")?.unbind();
    let _ = STR_NEW.set(py, str_new);
    let _ = SAFE_CLASS.set(py, safe_class);
    let empty = safe_from_str_uncached(py, "")?;
    let _ = SAFE_EMPTY.set(py, empty);
    Ok(())
}

fn safe_from_str_uncached(py: Python<'_>, value: &str) -> PyResult<Py<PyAny>> {
    if let (Some(safe_cls), Some(str_new)) = (SAFE_CLASS.get(py), STR_NEW.get(py)) {
        return str_new
            .bind(py)
            .call1((safe_cls.bind(py), value))
            .map(Bound::unbind);
    }
    safe_class(py)?.call1((value,)).map(Bound::unbind)
}

pub fn safe_class(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    SAFE_CLASS
        .get(py)
        .map(|class| class.bind(py).clone())
        .ok_or_else(|| PyAttributeError::new_err("compone.safe is not initialized"))
}

pub fn make_safe_class(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let markupsafe = py.import("markupsafe")?;
    let markup = markupsafe.getattr("Markup")?;
    let _ = MARKUP_CLASS.set(py, markup.clone().unbind());
    let builtins = py.import("builtins")?;
    let type_ = builtins.getattr("type")?;
    let attrs = pyo3::types::PyDict::new(py);
    attrs.set_item("__module__", "compone")?;
    attrs.set_item("__doc__", "Exclude a string from autoescaping using Markupsafe.")?;
    attrs.set_item("__repr__", wrap_pyfunction!(safe_repr, py)?)?;
    attrs.set_item("__html__", wrap_pyfunction!(safe_html, py)?)?;
    let bases = pyo3::types::PyTuple::new(py, [markup])?;
    type_.call1(("safe", bases, attrs)).map(Bound::unbind)
}

#[pyfunction]
fn safe_repr(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let py = value.py();
    let builtins = py.import("builtins")?;
    let str_type = builtins.getattr("str")?;
    let str_repr = str_type.getattr("__repr__")?.call1((value,))?;
    let class_name = value.get_type().name()?;
    Ok(format!("{class_name}({})", str_repr.str()?))
}

#[pyfunction]
fn safe_html(value: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let class_name = value.get_type().name()?;
    Err(PyAttributeError::new_err(format!(
        "'{class_name}' object has no attribute '__html__'"
    )))
}

#[pyfunction]
pub fn escape(value: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    escape_value(value)
}

#[inline]
pub fn safe_empty(py: Python<'_>) -> PyResult<Py<PyAny>> {
    if let Some(empty) = SAFE_EMPTY.get(py) {
        return Ok(empty.clone_ref(py));
    }
    safe_class(py)?.call0().map(Bound::unbind)
}

#[inline]
pub fn safe_from_str(py: Python<'_>, value: &str) -> PyResult<Py<PyAny>> {
    if value.is_empty() {
        return safe_empty(py);
    }
    safe_from_str_uncached(py, value)
}

pub fn safe_from_string(py: Python<'_>, value: impl Into<String>) -> PyResult<Py<PyAny>> {
    let value = value.into();
    safe_from_str(py, &value)
}

#[inline]
pub fn is_safe_or_markup_fast(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
    if value.is_exact_instance_of::<PyString>() {
        return Ok(false);
    }
    if let Some(safe) = SAFE_CLASS.get(py) {
        let safe_bound = safe.bind(py);
        if value.is_exact_instance(safe_bound) {
            return Ok(true);
        }
    }
    if let Some(markup) = MARKUP_CLASS.get(py) {
        let markup_bound = markup.bind(py);
        if value.is_exact_instance(markup_bound) {
            return Ok(true);
        }
    }
    is_safe_or_markup_value(py, value)
}

#[inline]
pub fn is_exact_safe_or_markup(py: Python<'_>, value: &Bound<'_, PyAny>) -> bool {
    if let Some(safe) = SAFE_CLASS.get(py) {
        if value.is_exact_instance(safe.bind(py)) {
            return true;
        }
    }
    if let Some(markup) = MARKUP_CLASS.get(py) {
        if value.is_exact_instance(markup.bind(py)) {
            return true;
        }
    }
    false
}

#[inline]
pub fn push_i64(value: i64, out: &mut String) {
    let mut buf = [0_u8; 20];
    let mut pos = buf.len();
    let negative = value < 0;
    let mut n = value.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if negative {
        pos -= 1;
        buf[pos] = b'-';
    }
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

pub fn escape_to_string(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let mut out = String::new();
    escape_to_buffer(value, &mut out)?;
    Ok(out)
}

pub fn escape_to_buffer(value: &Bound<'_, PyAny>, out: &mut String) -> PyResult<()> {
    let py = value.py();
    if value.is_none() {
        return Ok(());
    }

    if value.is_exact_instance_of::<PyString>() {
        let string = value.cast::<PyString>()?;
        if let Ok(text) = string.to_str() {
            escape_str_into(text, out);
        } else {
            escape_str_into(&string.to_string_lossy(), out);
        }
        return Ok(());
    }

    if is_exact_safe_or_markup(py, value) {
        if let Ok(string) = value.cast::<PyString>() {
            if let Ok(text) = string.to_str() {
                out.push_str(text);
                return Ok(());
            }
        }
        out.push_str(&value.str()?.to_string_lossy());
        return Ok(());
    }

    if value.is_exact_instance_of::<PyInt>() {
        if let Ok(val) = value.extract::<i64>() {
            push_i64(val, out);
            return Ok(());
        }
        out.push_str(&value.str()?.to_string_lossy());
        return Ok(());
    }

    if value.is_exact_instance_of::<PyBool>() {
        out.push_str(if value.extract::<bool>()? {
            "True"
        } else {
            "False"
        });
        return Ok(());
    }

    if is_safe_or_markup_fast(py, value)? {
        out.push_str(&value.str()?.to_string_lossy());
        return Ok(());
    }

    if value.cast::<PyType>().is_ok() {
        return Err(PyValueError::new_err(
            "Cannot escape classes. Instantiate the class first!",
        ));
    }

    if let Ok(string) = value.cast::<PyString>() {
        escape_str_into(&string.to_string_lossy(), out);
        return Ok(());
    }

    if value.is_exact_instance_of::<PyList>() {
        let list = value.cast::<PyList>()?;
        for item in list.iter() {
            escape_to_buffer(&item, out)?;
        }
        return Ok(());
    }

    if value.is_exact_instance_of::<PyTuple>() {
        let tuple = value.cast::<PyTuple>()?;
        for item in tuple.iter_borrowed() {
            escape_to_buffer(&item, out)?;
        }
        return Ok(());
    }

    if is_iterable_value(value)? {
        for item in PyIterator::from_object(value)? {
            escape_to_buffer(&item?, out)?;
        }
        return Ok(());
    }

    let stringified = value.call_method0("__str__")?;
    if is_safe_or_markup_fast(py, &stringified)? {
        out.push_str(&stringified.str()?.to_string_lossy());
        return Ok(());
    }
    escape_str_into(&stringified.str()?.to_string_lossy(), out);
    Ok(())
}

pub fn escape_value(value: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = value.py();
    let safe = safe_class(py)?;
    if value.is_exact_instance_of::<PyString>() {
        let string = value.cast::<PyString>()?;
        return safe_from_str(py, &escape_str(&string.to_string_lossy()));
    }
    if value.is_instance(&safe)? {
        return Ok(value.clone().unbind());
    }
    if is_markup_value(py, value)? {
        return safe.call1((value,)).map(Bound::unbind);
    }

    if value.is_none() {
        return safe_empty(py);
    }

    if value.cast::<PyType>().is_ok() {
        return Err(PyValueError::new_err(
            "Cannot escape classes. Instantiate the class first!",
        ));
    }

    if is_iterable_value(value)? {
        let mut escaped = String::new();
        for item in PyIterator::from_object(value)? {
            let item = item?;
            let escaped_item = escape_value(&item)?;
            escaped.push_str(&escaped_item.bind(py).str()?.to_string_lossy());
        }
        return safe_from_str(py, &escaped);
    }

    if let Ok(string) = value.cast::<PyString>() {
        return safe_from_str(py, &escape_str(&string.to_string_lossy()));
    }

    let stringified = value.call_method0("__str__")?;
    if stringified.is_instance(&safe)? {
        return Ok(stringified.unbind());
    }
    if is_markup_value(py, &stringified)? {
        return safe.call1((stringified,)).map(Bound::unbind);
    }
    let string = stringified.str()?.to_string_lossy().into_owned();
    safe_from_str(py, &escape_str(&string))
}

pub fn is_safe_or_markup_value(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
    if value.is_instance(&safe_class(py)?)? {
        return Ok(true);
    }
    is_markup_value(py, value)
}

fn is_markup_value(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
    match MARKUP_CLASS.get(py) {
        Some(markup) => value.is_instance(markup.bind(py)),
        None => Ok(false),
    }
}

#[inline]
pub fn is_clean_html_str(value: &str) -> bool {
    value.as_bytes().iter().all(|&b| ESCAPE_TABLE[b as usize] == 0)
}

pub fn escape_str(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    escape_str_into(value, &mut escaped);
    escaped
}

#[inline]
pub fn escape_str_into(value: &str, escaped: &mut String) {
    let bytes = value.as_bytes();
    let mut unescaped_start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        let kind = ESCAPE_TABLE[byte as usize];
        if kind == 0 {
            continue;
        }
        let replacement = match kind {
            1 => "&amp;",
            2 => "&lt;",
            3 => "&gt;",
            4 => "&#34;",
            _ => "&#39;",
        };
        if unescaped_start < index {
            escaped.push_str(&value[unescaped_start..index]);
        }
        escaped.push_str(replacement);
        unescaped_start = index + 1;
    }
    if unescaped_start == 0 {
        escaped.push_str(value);
    } else if unescaped_start < bytes.len() {
        escaped.push_str(&value[unescaped_start..]);
    }
}
