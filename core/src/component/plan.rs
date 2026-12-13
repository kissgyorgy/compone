//! Direct rendering for functions consisting of a single HTML expression.
//!
//! Recognize a closed set of operations, never evaluate the function to infer a
//! template. Unknown instructions, bindings or input types use normal Python
//! evaluation. In particular, a failed plan must not have run any user code.

mod compiler;

use super::{
    cache_class_metadata, html_class_pieces, is_single_html_class, ClassMetadata, RustComponent,
};
use crate::escape::escape_str_into;
use crate::html::render_attributes_into;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyInt, PyList, PyModule, PyString, PyType};
use std::sync::Arc;

static HTML: PyOnceLock<(Py<PyModule>, Py<PyDict>)> = PyOnceLock::new();

pub(crate) fn register_html(html: &Bound<'_, PyModule>) -> PyResult<()> {
    let exports = html.dict().copy()?;
    let _ = HTML.set(html.py(), (html.clone().unbind(), exports.unbind()));
    Ok(())
}

pub(super) fn prepare(func: &Bound<'_, PyAny>, cls: &Bound<'_, PyType>) {
    let Ok(mut metadata) = ClassMetadata::from_type(cls) else {
        return;
    };
    // A nested plan may be called either positionally or via **item.
    let signature = &metadata.signature;
    if metadata.pass_children
        || !signature.all_required_positional
        || !signature.all_pos_or_kw_no_varkw
    {
        return;
    }
    if let Some(plan) = compiler::compile(func, &metadata) {
        metadata.plan = Some(Arc::new(plan));
        cache_class_metadata(cls.as_type_ptr() as usize, metadata);
    }
}

struct Binding {
    namespace: Py<PyDict>,
    name: Py<PyString>,
    expected: Py<PyAny>,
}

pub(super) struct RenderPlan {
    func: Py<PyAny>,
    code: Py<PyAny>,
    bindings: Vec<Binding>,
    dependencies: Vec<Arc<RenderPlan>>,
    depth: usize,
    params: Arc<[Py<PyString>]>,
    body: Fragment,
}

struct Fragment {
    ops: Vec<Op>,
    list_item: bool,
}

enum Op {
    Literal(String),
    Text(Input),
    Attribute(Py<PyString>, Input),
    Each(usize, Vec<Op>),
    Call(Arc<RenderPlan>, Arguments),
}

enum Arguments {
    Positional(Vec<Input>),
    ItemKeywords,
}

enum Input {
    Arg(usize),
    Item,
    Field(Py<PyString>),
    Prefixed(String, usize),
}

impl RenderPlan {
    fn current(&self, py: Python<'_>) -> Option<()> {
        let code = self.func.bind(py)
            .getattr(pyo3::intern!(py, "__code__")).ok()?;
        if !code.is(&self.code) {
            return None;
        }
        for binding in &self.bindings {
            let value = binding.namespace.bind(py).get_item(&binding.name).ok()??;
            if !value.is(&binding.expected) {
                return None;
            }
        }
        // Check a repeated component once, not once per row.
        for dependency in &self.dependencies {
            dependency.current(py)?;
        }
        Some(())
    }

    pub(super) fn render(&self, slf: &Bound<'_, RustComponent>, out: &mut String) -> bool {
        let py = slf.py();
        if self.current(py).is_none() {
            return false;
        }
        let start = out.len();
        let args = super::clone_args(py, &slf.borrow().args);
        if emit(py, &self.body.ops, &args, None, out).is_some() {
            true
        } else {
            out.truncate(start);
            false
        }
    }
}

impl Input {
    fn resolve<'py>(
        &self,
        py: Python<'py>,
        args: &[Py<PyAny>],
        item: Option<&Bound<'py, PyAny>>,
    ) -> Option<Bound<'py, PyAny>> {
        match self {
            Self::Arg(index) => Some(args.get(*index)?.bind(py).clone()),
            Self::Item => Some(item?.clone()),
            Self::Field(key) => {
                let dict = item?.cast_exact::<PyDict>().ok()?;
                // A custom key could execute __eq__ during lookup.
                if !dict.iter().all(|(k, _)| k.is_exact_instance_of::<PyString>()) {
                    return None;
                }
                dict.get_item(key).ok()?
            }
            Self::Prefixed(prefix, index) => {
                let value = args.get(*index)?.bind(py).cast_exact::<PyString>().ok()?;
                Some(PyString::new(py, &format!("{prefix}{}", value.to_str().ok()?)).into_any())
            }
        }
    }
}

fn emit<'py>(
    py: Python<'py>,
    ops: &[Op],
    args: &[Py<PyAny>],
    item: Option<&Bound<'py, PyAny>>,
    out: &mut String,
) -> Option<()> {
    for op in ops {
        match op {
            Op::Literal(s) => out.push_str(s),
            Op::Text(input) => {
                let value = input.resolve(py, args, item)?;
                let text = value.cast_exact::<PyString>().ok()?.to_str().ok()?;
                escape_str_into(text, out);
            }
            Op::Attribute(key, input) => {
                let value = input.resolve(py, args, item)?;
                attribute(key.bind(py), value, out)?;
            }
            Op::Each(index, body) => {
                let list = args.get(*index)?.bind(py).cast_exact::<PyList>().ok()?;
                for row in list.iter() {
                    emit(py, body, args, Some(&row), out)?;
                }
            }
            Op::Call(plan, inputs) => {
                let mut values = super::Args::new();
                match inputs {
                    Arguments::Positional(inputs) => {
                        for input in inputs {
                            values.push(input.resolve(py, args, item)?.unbind());
                        }
                    }
                    Arguments::ItemKeywords => {
                        let dict = item?.cast_exact::<PyDict>().ok()?;
                        if dict.len() != plan.params.len() {
                            return None;
                        }
                        for (param, (key, value)) in plan.params.iter().zip(dict.iter()) {
                            if !key.is(param) {
                                return None;
                            }
                            values.push(value.unbind());
                        }
                    }
                }
                emit(py, &plan.body.ops, &values, None, out)?;
            }
        }
    }
    Some(())
}

fn attribute(key: &Bound<'_, PyString>, value: Bound<'_, PyAny>, out: &mut String) -> Option<()> {
    let py = key.py();
    if key.to_str().ok()? == "class_" {
        // No element is exposed, so the normalized classes need not become
        // a mutable Python list just to be joined again by the renderer.
        let text = value.cast_exact::<PyString>().ok()?.to_str().ok()?;
        let pieces = if is_single_html_class(text) {
            smallvec::smallvec![text]
        } else {
            html_class_pieces(text)
        };
        if let Some((first, rest)) = pieces.split_first() {
            out.push_str(" class=\"");
            escape_str_into(first, out);
            for piece in rest {
                out.push(' ');
                escape_str_into(piece, out);
            }
            out.push('"');
        }
        return Some(());
    }
    if !value.is_exact_instance_of::<PyString>() && !value.is_exact_instance_of::<PyInt>() {
        return None;
    }
    render_attributes_into(py, &[(key.clone().unbind(), value.unbind())], out).ok()
}
