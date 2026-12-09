use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

use crate::component::{empty_param_specs, empty_signature, make_dynamic_class, make_dynamic_subclass};
use crate::escape::{
    escape_str, escape_str_into, escape_to_string, is_exact_safe_or_markup, is_safe_or_markup_fast,
    is_safe_or_markup_value, push_i64, safe_from_string,
};
use crate::utils::{classes, is_python_keyword};

pub fn attrs_to_dict(attrs: &Bound<'_, PyAny>, target: &Bound<'_, PyDict>) -> PyResult<()> {
    for item in attrs.call_method0("items")?.try_iter()? {
        let item = item?;
        let pair = item.cast::<PyTuple>()?;
        target.set_item(pair.get_item(0)?, pair.get_item(1)?)?;
    }
    Ok(())
}

pub fn parse_html_class(kwargs: &Bound<'_, PyDict>) -> PyResult<()> {
    let Some(class_value) = kwargs.get_item("class_")? else {
        return Ok(());
    };
    let args = PyTuple::new(kwargs.py(), [class_value])?;
    let parsed = classes(&args)?;
    if !parsed.is_empty() {
        kwargs.set_item("class_", parsed)?;
    }
    Ok(())
}

#[inline]
pub fn render_attributes_into(
    py: Python<'_>,
    props: &[(Py<PyString>, Py<PyAny>)],
    rendered: &mut String,
) -> PyResult<()> {
    let has_bool = props
        .iter()
        .any(|(_, value)| value.bind(py).is_exact_instance_of::<PyBool>());

    if has_bool {
        for (raw_key, raw_value) in props {
            let value = raw_value.bind(py);
            if value.is_exact_instance_of::<PyBool>() && value.extract::<bool>()? {
                rendered.push(' ');
                push_py_attribute_key(py, raw_key, rendered);
            }
        }
    }

    for (raw_key, raw_value) in props {
        let value = raw_value.bind(py);
        if value.is_none() || (has_bool && value.is_exact_instance_of::<PyBool>()) {
            continue;
        }

        if value.is_exact_instance_of::<PyString>() {
            let s = value.cast::<PyString>()?;
            let owned;
            let text = if let Ok(s_ref) = s.to_str() {
                s_ref
            } else {
                owned = s.to_string_lossy();
                owned.as_ref()
            };
            if text.contains('"') && text.contains('\'') {
                return Err(PyValueError::new_err(
                    "Both single and double quotes in attribute value",
                ));
            }
            rendered.push(' ');
            push_py_attribute_key(py, raw_key, rendered);
            rendered.push_str("=\"");
            escape_str_into(text, rendered);
            rendered.push('"');
            continue;
        }

        if value.is_exact_instance_of::<PyInt>() {
            if let Ok(int_val) = value.extract::<i64>() {
                rendered.push(' ');
                push_py_attribute_key(py, raw_key, rendered);
                rendered.push_str("=\"");
                push_i64(int_val, rendered);
                rendered.push('"');
                continue;
            }
        }

        if value.is_exact_instance_of::<PyTuple>() {
            let values = value.cast::<PyTuple>()?;
            rendered.push(' ');
            push_py_attribute_key(py, raw_key, rendered);
            rendered.push_str("=\"");
            render_attribute_sequence(values.iter_borrowed().map(|b| b.to_owned()), rendered)?;
            rendered.push('"');
            continue;
        }

        if value.is_exact_instance_of::<PyList>() {
            let values = value.cast::<PyList>()?;
            rendered.push(' ');
            push_py_attribute_key(py, raw_key, rendered);
            rendered.push_str("=\"");
            render_attribute_sequence(values.iter(), rendered)?;
            rendered.push('"');
            continue;
        }

        if value.is_exact_instance_of::<PyFloat>() {
            rendered.push(' ');
            push_py_attribute_key(py, raw_key, rendered);
            rendered.push_str("=\"");
            escape_str_into(&value.str()?.to_string_lossy(), rendered);
            rendered.push('"');
            continue;
        }

        if is_safe_or_markup_fast(py, value)? {
            let owned;
            let text = if is_exact_safe_or_markup(py, value) {
                if let Ok(s) = value.cast::<PyString>() {
                    if let Ok(s_ref) = s.to_str() {
                        s_ref
                    } else {
                        owned = value.str()?.to_string_lossy().into_owned();
                        owned.as_str()
                    }
                } else {
                    owned = value.str()?.to_string_lossy().into_owned();
                    owned.as_str()
                }
            } else {
                owned = value.str()?.to_string_lossy().into_owned();
                owned.as_str()
            };
            if text.contains('"') && text.contains('\'') {
                return Err(PyValueError::new_err(
                    "Both single and double quotes in attribute value",
                ));
            }
            rendered.push(' ');
            push_py_attribute_key(py, raw_key, rendered);
            rendered.push('=');
            let quote = if text.contains('"') { '\'' } else { '"' };
            rendered.push(quote);
            rendered.push_str(text);
            rendered.push(quote);
            continue;
        }

        let escaped_value = render_attribute_value(value)?;
        rendered.push(' ');
        push_py_attribute_key(py, raw_key, rendered);
        rendered.push('=');
        let quote = if escaped_value.contains('"') { '\'' } else { '"' };
        rendered.push(quote);
        rendered.push_str(&escaped_value);
        rendered.push(quote);
    }

    Ok(())
}

#[inline]
fn push_py_attribute_key(py: Python<'_>, raw_key: &Py<PyString>, rendered: &mut String) {
    let key_bound = raw_key.bind(py);
    if let Ok(key_str) = key_bound.to_str() {
        render_attribute_key_into(key_str, rendered);
    } else {
        render_attribute_key_into(&key_bound.to_string_lossy(), rendered);
    }
}

fn render_attribute_sequence<'py>(
    values: impl Iterator<Item = Bound<'py, PyAny>>,
    rendered: &mut String,
) -> PyResult<()> {
    let mut first = true;
    for item in values {
        if first {
            first = false;
        } else {
            rendered.push(' ');
        }
        if item.is_exact_instance_of::<PyString>() {
            let s = item.cast::<PyString>()?;
            if let Ok(text) = s.to_str() {
                escape_str_into(text, rendered);
            } else {
                escape_str_into(&s.to_string_lossy(), rendered);
            }
        } else {
            escape_str_into(&item.str()?.to_string_lossy(), rendered);
        }
    }
    Ok(())
}

#[inline]
fn render_attribute_key_into(raw_key: &str, rendered: &mut String) {
    if raw_key == "class_" {
        rendered.push_str("class");
        return;
    }
    if !raw_key
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'_' | b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        rendered.push_str(raw_key);
        return;
    }
    let key = match raw_key.strip_suffix('_') {
        Some(no_underscore) if is_python_keyword(no_underscore) => no_underscore,
        _ => raw_key,
    };
    let mut parts = key.split('_');
    if let Some(first) = parts.next() {
        escape_str_into(first, rendered);
    }
    for part in parts {
        rendered.push('-');
        escape_str_into(part, rendered);
    }
}

fn render_attribute_value(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let py = value.py();
    if let Ok(string) = value.cast::<PyString>() {
        let value_string = string.to_string_lossy().into_owned();
        if value_string.contains('"') && value_string.contains('\'') {
            return Err(PyValueError::new_err(
                "Both single and double quotes in attribute value",
            ));
        }
        if value.is_exact_instance_of::<PyString>() {
            return Ok(escape_str(&value_string));
        }
        if is_safe_or_markup_value(py, value)? {
            return Ok(value_string);
        }
        return Ok(escape_str(&value_string));
    }

    if is_safe_or_markup_value(py, value)? {
        return Ok(value.str()?.to_string_lossy().into_owned());
    }

    if let Ok(value_int) = value.cast::<PyInt>() {
        if let Ok(value_i64) = value_int.extract::<i64>() {
            return Ok(value_i64.to_string());
        }
        return Ok(escape_str(&value.str()?.to_string_lossy()));
    }

    if value.cast::<PyFloat>().is_ok() {
        return Ok(escape_str(&value.str()?.to_string_lossy()));
    }

    if value.cast::<PyTuple>().is_ok() || value.cast::<PyList>().is_ok() {
        let mut joined = String::new();
        for elem in value.try_iter()? {
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(&elem?.str()?.to_string_lossy());
        }
        return Ok(escape_str(&joined));
    }

    escape_to_string(value)
}

#[pyfunction]
#[allow(non_snake_case)]
pub fn Element(py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    make_element_class(
        py,
        name,
        &capitalize(name),
        "element",
        false,
        false,
        None,
        "compone.elements",
    )
}

#[pyfunction]
#[allow(non_snake_case)]
pub fn VoidElement(py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    make_element_class(
        py,
        name,
        &capitalize(name),
        "void",
        false,
        false,
        None,
        "compone.elements",
    )
}

#[pyfunction]
#[allow(non_snake_case)]
pub fn CustomHTMLElement(
    py: Python<'_>,
    name: &str,
    class_: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    let attrs = PyDict::new(py);
    attrs.set_item("_name", name)?;
    let module: String = class_.getattr("__module__")?.extract()?;
    make_dynamic_subclass(py, &capitalize(name), &module, class_, &attrs)
}

#[pyfunction]
#[allow(non_snake_case)]
pub fn MetaCharset(py: Python<'_>) -> PyResult<Py<PyAny>> {
    safe_from_string(py, "<meta charset=\"utf-8\">")
}

#[pyfunction(name = "_HTMLElement")]
pub fn html_element(py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    make_element_class(
        py,
        name,
        &capitalize(name),
        "element",
        true,
        false,
        None,
        "compone.html",
    )
}

#[pyfunction(name = "_VoidHTMLElement")]
pub fn void_html_element(py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    make_element_class(
        py,
        name,
        &capitalize(name),
        "void",
        true,
        false,
        None,
        "compone.html",
    )
}

pub fn make_element_class(
    py: Python<'_>,
    name: &str,
    class_name: &str,
    kind: &str,
    html: bool,
    list_only: bool,
    default_attrs: Option<&Bound<'_, PyDict>>,
    module: &str,
) -> PyResult<Py<PyAny>> {
    let attrs = PyDict::new(py);
    attrs.set_item("_kind", kind)?;
    attrs.set_item("_name", name)?;
    attrs.set_item("_html", html)?;
    attrs.set_item("_list_only", list_only)?;
    attrs.set_item("_children_positional_index", py.None())?;
    attrs.set_item("_sig", empty_signature(py)?)?;
    attrs.set_item("_param_specs", empty_param_specs(py)?)?;
    attrs.set_item("_positional_args", Vec::<String>::new())?;
    attrs.set_item("_var_keyword", "kwargs")?;
    match default_attrs {
        Some(default_attrs) => attrs.set_item("_attributes", default_attrs)?,
        None => attrs.set_item("_attributes", py.None())?,
    }
    make_dynamic_class(py, class_name, module, &attrs)
}

pub fn make_xml_comment_class(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let attrs = PyDict::new(py);
    attrs.set_item("_kind", "comment")?;
    attrs.set_item("_name", "Comment")?;
    attrs.set_item("_html", false)?;
    attrs.set_item("_list_only", false)?;
    attrs.set_item("_children_positional_index", py.None())?;
    attrs.set_item("_sig", empty_signature(py)?)?;
    attrs.set_item("_param_specs", empty_param_specs(py)?)?;
    attrs.set_item("_positional_args", Vec::<String>::new())?;
    attrs.set_item("_var_keyword", "kwargs")?;
    attrs.set_item("_attributes", py.None())?;
    make_dynamic_class(py, "Comment", "compone.xml", &attrs)
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut output = String::new();
    output.extend(first.to_uppercase());
    output.push_str(&chars.as_str().to_lowercase());
    output
}

pub fn add_html_exports(_py: Python<'_>, module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(classes, module)?)?;
    module.add_function(wrap_pyfunction!(CustomHTMLElement, module)?)?;
    module.add_function(wrap_pyfunction!(MetaCharset, module)?)?;
    Ok(())
}

#[pyfunction(name = "_ListHTMLElement")]
pub fn list_html_element(py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
    make_element_class(
        py,
        name,
        &capitalize(name),
        "element",
        true,
        true,
        None,
        "compone.html",
    )
}

#[pyfunction(name = "_HTMLElementWithAttributes")]
pub fn html_element_with_attributes(
    py: Python<'_>,
    name: &str,
    class_name: &str,
    attrs: &Bound<'_, PyDict>,
) -> PyResult<Py<PyAny>> {
    make_element_class(
        py,
        name,
        class_name,
        "element",
        true,
        false,
        Some(attrs),
        "compone.html",
    )
}
