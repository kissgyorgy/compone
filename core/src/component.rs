use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use pyo3::exceptions::{
    PyAssertionError, PyAttributeError, PySyntaxError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyIterator, PyList, PyString, PyTuple, PyType};
use smallvec::SmallVec;

use crate::escape::{
    escape_str_into, escape_to_buffer, is_clean_html_str, is_safe_or_markup_value, safe_empty,
    safe_from_str,
};
use crate::html::{attrs_to_dict, parse_html_class, render_attributes_into};
use crate::utils::{classes, is_python_keyword};

const MAX_CLASS_CACHE_ENTRIES: usize = 65536;
const MAX_RENDER_CACHE_ENTRIES: usize = 4096;
const MAX_RENDER_CACHE_KEY_VALUES: usize = 512;
const MAX_RENDER_CACHE_KEY_DEPTH: usize = 16;
const CLASS_METADATA_CACHE_SLOTS: usize = 256;
const EMPTY_RENDER_CACHE_SLOTS: usize = 256;
const LAST_RENDER_CACHE_SLOTS: usize = 256;
const RENDER_CACHE_BLOOM_WORDS: usize = 64;
const MAX_RETAINED_RENDER_BUF_CAP: usize = 65536;

type Args = SmallVec<[Py<PyAny>; 4]>;
type Kwargs = SmallVec<[(Py<PyString>, Py<PyAny>); 2]>;
type Children = SmallVec<[Py<PyAny>; 2]>;

#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(byte)).wrapping_mul(0x9e37_79b1_85eb_ca87);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.0 = value as u64;
    }
}

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<IdentityHasher>>;

static CLASS_ATTR_NAME: PyOnceLock<Py<PyString>> = PyOnceLock::new();
static CHILDREN_ATTR_NAME: PyOnceLock<Py<PyString>> = PyOnceLock::new();
static NONE_PTR: PyOnceLock<usize> = PyOnceLock::new();
static TRUE_PTR: PyOnceLock<usize> = PyOnceLock::new();
static FALSE_PTR: PyOnceLock<usize> = PyOnceLock::new();

struct ClassMetadataCacheEntry {
    type_ptr: usize,
    metadata: Arc<ClassMetadata>,
}

struct EmptyRenderedCacheEntry {
    type_ptr: usize,
    safe: Py<PyAny>,
}

struct LastRenderedCacheEntry {
    type_ptr: usize,
    key: Rc<FlatRenderCacheKey>,
    entry: Rc<RenderedCacheEntry>,
    misses: u8,
}

type RenderCacheBucket = SmallVec<[(Rc<FlatRenderCacheKey>, Rc<RenderedCacheEntry>); 1]>;

thread_local! {
    static PARENT_STACK: RefCell<Vec<Py<PyAny>>> = const { RefCell::new(Vec::new()) };
    static CLASS_CACHE: RefCell<FastHashMap<usize, Arc<ClassMetadata>>> =
        RefCell::new(FastHashMap::default());
    static CLASS_CACHE_INDEX: RefCell<Vec<Option<ClassMetadataCacheEntry>>> = RefCell::new(
        (0..CLASS_METADATA_CACHE_SLOTS).map(|_| None).collect()
    );
    static EMPTY_RENDER_CACHE: RefCell<Vec<Option<EmptyRenderedCacheEntry>>> = RefCell::new(
        (0..EMPTY_RENDER_CACHE_SLOTS).map(|_| None).collect()
    );
    static RENDER_CACHE: RefCell<FastHashMap<u64, RenderCacheBucket>> =
        RefCell::new(FastHashMap::default());
    static RENDER_CACHE_COUNT: Cell<usize> = const { Cell::new(0) };
    static RENDER_CACHE_BLOOM: RefCell<[u64; RENDER_CACHE_BLOOM_WORDS]> =
        const { RefCell::new([0; RENDER_CACHE_BLOOM_WORDS]) };
    static LAST_RENDER_CACHE: RefCell<Vec<Option<LastRenderedCacheEntry>>> = RefCell::new(
        (0..LAST_RENDER_CACHE_SLOTS).map(|_| None).collect()
    );
    static RENDER_CACHE_ADMISSION_BLOOM: RefCell<[u64; RENDER_CACHE_BLOOM_WORDS]> =
        const { RefCell::new([0; RENDER_CACHE_BLOOM_WORDS]) };
    static RENDER_BUF: RefCell<Option<String>> = RefCell::new(Some(String::with_capacity(512)));
}

pub fn init_context_var(py: Python<'_>) -> PyResult<()> {
    let _ = CLASS_ATTR_NAME.set(py, PyString::intern(py, "class_").unbind());
    let _ = CHILDREN_ATTR_NAME.set(py, PyString::intern(py, "children").unbind());
    let _ = NONE_PTR.set(py, py.None().as_ptr() as usize);
    let _ = TRUE_PTR.set(py, PyBool::new(py, true).as_ptr() as usize);
    let _ = FALSE_PTR.set(py, PyBool::new(py, false).as_ptr() as usize);

    PARENT_STACK.with(|stack| stack.borrow_mut().clear());
    CLASS_CACHE.with(|cache| cache.borrow_mut().clear());
    CLASS_CACHE_INDEX.with(|cache| {
        for entry in cache.borrow_mut().iter_mut() {
            *entry = None;
        }
    });
    EMPTY_RENDER_CACHE.with(|cache| {
        for entry in cache.borrow_mut().iter_mut() {
            *entry = None;
        }
    });
    RENDER_CACHE.with(|cache| cache.borrow_mut().clear());
    RENDER_CACHE_COUNT.with(|count| count.set(0));
    RENDER_CACHE_BLOOM.with(|bloom| bloom.borrow_mut().fill(0));
    LAST_RENDER_CACHE.with(|cache| {
        for entry in cache.borrow_mut().iter_mut() {
            *entry = None;
        }
    });
    RENDER_CACHE_ADMISSION_BLOOM.with(|bloom| bloom.borrow_mut().fill(0));
    RENDER_BUF.with(|buf| {
        *buf.borrow_mut() = Some(String::with_capacity(512));
    });
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ComponentKind {
    Void,
    Element,
    Func,
    Class,
    Comment,
    Unknown,
}

impl ComponentKind {
    fn from_str(value: &str) -> Self {
        match value {
            "void" => Self::Void,
            "element" => Self::Element,
            "func" => Self::Func,
            "class" => Self::Class,
            "comment" => Self::Comment,
            _ => Self::Unknown,
        }
    }
}

struct ComponentExtra {
    bound_args: Option<Py<PyAny>>,
    original_kwargs: Option<Kwargs>,
    parent: Option<Py<PyAny>>,
    user_instance: Option<Py<PyAny>>,
}

impl ComponentExtra {
    fn new() -> Self {
        Self {
            bound_args: None,
            original_kwargs: None,
            parent: None,
            user_instance: None,
        }
    }
}

enum InlineKwargs {
    Empty,
    One([(Py<PyString>, Py<PyAny>); 1]),
    Many(Box<Kwargs>),
}

impl InlineKwargs {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_) => false,
            Self::Many(v) => v.is_empty(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(v) => v.len(),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[(Py<PyString>, Py<PyAny>)] {
        match self {
            Self::Empty => &[],
            Self::One(pair) => pair.as_slice(),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::One([(k, v)]) => Self::One([(k.clone_ref(py), v.clone_ref(py))]),
            Self::Many(v) => Self::Many(Box::new(clone_kwarg_vec(py, v))),
        }
    }

    #[inline]
    fn from_vec(mut v: Kwargs) -> Self {
        match v.len() {
            0 => Self::Empty,
            1 => Self::One([v.pop().expect("len == 1")]),
            _ => Self::Many(Box::new(v)),
        }
    }
}

enum InlineChildren {
    Empty,
    One([Py<PyAny>; 1]),
    Many(Box<Children>),
}

impl InlineChildren {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_) => false,
            Self::Many(v) => v.is_empty(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(v) => v.len(),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[Py<PyAny>] {
        match self {
            Self::Empty => &[],
            Self::One(item) => item.as_slice(),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    fn push(&mut self, item: Py<PyAny>) {
        match self {
            Self::Empty => *self = Self::One([item]),
            Self::One(_) => {
                let Self::One([first]) = std::mem::replace(self, Self::Empty) else {
                    unreachable!();
                };
                let mut vec = Children::new();
                vec.push(first);
                vec.push(item);
                *self = Self::Many(Box::new(vec));
            }
            Self::Many(v) => v.push(item),
        }
    }

    #[inline]
    fn from_vec(mut v: Children) -> Self {
        match v.len() {
            0 => Self::Empty,
            1 => Self::One([v.pop().expect("len == 1")]),
            _ => Self::Many(Box::new(v)),
        }
    }
}

#[pyclass(name = "_ComponentBase", subclass)]
pub struct RustComponent {
    type_ptr: usize,
    kind: ComponentKind,
    args: Args,
    kwargs: InlineKwargs,
    children: InlineChildren,
    extra: Option<Box<ComponentExtra>>,
}

impl RustComponent {
    #[inline]
    fn extra_mut(&mut self) -> &mut ComponentExtra {
        self.extra.get_or_insert_with(|| Box::new(ComponentExtra::new()))
    }
}

#[pymethods]
impl RustComponent {
    #[new]
    #[classmethod]
    #[pyo3(signature = (*args, **kwargs))]
    fn new(
        cls: &Bound<'_, PyType>,
        args: &Bound<'_, PyTuple>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let py = cls.py();
        let type_ptr = cls.as_type_ptr() as usize;
        if let Some(result) = try_build_fast_component_from_cache(py, type_ptr, args, kwargs)? {
            return Ok(result);
        }
        let metadata = class_metadata_for_type(cls)?;
        build_component_from_tuple_dict(py, cls.as_any(), type_ptr, metadata, args, kwargs)
    }

    #[getter]
    fn _bound_args(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        get_bound_args_object(slf)
    }

    #[getter]
    fn _children(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let borrowed = slf.borrow();
        let items: SmallVec<[Bound<'_, PyAny>; 2]> = borrowed
            .children
            .as_slice()
            .iter()
            .map(|item| item.bind(py).clone())
            .collect();
        Ok(PyTuple::new(py, items)?.unbind().into_any())
    }

    #[setter]
    fn set__children(slf: &Bound<'_, Self>, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let children = children_from_value(value)?;
        slf.borrow_mut().children = children;
        Ok(())
    }

    #[getter]
    fn children(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        RustComponent::_children(slf)
    }

    #[getter]
    fn props(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let props = build_props_dict(slf)?;
        let py = slf.py();
        let types = py.import("types")?;
        let proxy = types.getattr("MappingProxyType")?.call1((props,))?;
        Ok(proxy.unbind())
    }

    #[getter]
    fn _original_kwargs(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let borrowed = slf.borrow();
        if let Some(extra) = &borrowed.extra {
            if let Some(kwargs) = &extra.original_kwargs {
                return Ok(dict_from_py_items(py, kwargs)?.unbind().into_any());
            }
        }
        if matches!(borrowed.kind, ComponentKind::Element | ComponentKind::Void) {
            Ok(dict_from_py_items(py, borrowed.kwargs.as_slice())?.unbind().into_any())
        } else {
            Ok(py.None())
        }
    }

    #[staticmethod]
    fn _check_keywords(func: &Bound<'_, PyAny>, kwargs: &Bound<'_, PyDict>) -> PyResult<()> {
        check_keywords(func, Some(kwargs))
    }

    #[pyo3(signature = (*args, **kwargs))]
    fn _bind_args(
        slf: &Bound<'_, Self>,
        args: &Bound<'_, PyTuple>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let type_ptr = slf.borrow().type_ptr;
        let cls = with_class_metadata_by_ptr(type_ptr, slf, |m| m._cls_owner.clone_ref(py))?;
        Ok(bind_args(cls.bind(py), args, kwargs)?.unbind())
    }

    fn _check_common_props(slf: &Bound<'_, Self>, kwargs: &Bound<'_, PyDict>) -> PyResult<()> {
        check_common_props(slf, kwargs)
    }

    #[pyo3(signature = (**kwargs))]
    fn replace(slf: &Bound<'_, Self>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Py<PyAny>> {
        let empty_kwargs;
        let kwargs = match kwargs {
            Some(kwargs) => kwargs,
            None => {
                empty_kwargs = PyDict::new(slf.py());
                &empty_kwargs
            }
        };
        check_keywords_for_name(Some(kwargs), "compone", "replace")?;
        check_common_props(slf, kwargs)?;
        make_new(slf, kwargs)
    }

    #[pyo3(signature = (**kwargs))]
    fn append(slf: &Bound<'_, Self>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let empty_kwargs;
        let kwargs = match kwargs {
            Some(kwargs) => kwargs,
            None => {
                empty_kwargs = PyDict::new(py);
                &empty_kwargs
            }
        };
        let kwargs = prepare_append_kwargs(slf, kwargs)?;
        check_keywords_for_name(Some(&kwargs), "compone", "append")?;
        check_common_props(slf, &kwargs)?;

        let props = build_props_dict(slf)?;
        let appended = PyDict::new(py);
        for (key, value) in kwargs.iter() {
            let old_value = props.get_item(&key)?.ok_or_else(|| {
                PyTypeError::new_err("append expected an existing prop, but none was found")
            })?;
            let new_value = old_value.add(value)?;
            appended.set_item(key, new_value)?;
        }
        make_new(slf, &appended)
    }

    fn _make_new(
        slf: &Bound<'_, Self>,
        new_arguments: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        make_new(slf, new_arguments)
    }

    fn __enter__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let current = slf.as_any().clone().unbind();
        let parent = PARENT_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            let parent = stack.last().map(|item| item.clone_ref(py));
            stack.push(current.clone_ref(py));
            parent
        });
        slf.borrow_mut().extra_mut().parent = parent;
        Ok(current)
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        slf: &Bound<'_, Self>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let py = slf.py();
        PARENT_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            let _ = stack.pop();
        });
        let parent = slf
            .borrow()
            .extra
            .as_ref()
            .and_then(|extra| extra.parent.as_ref().map(|p| p.clone_ref(py)));
        if let Some(parent) = parent {
            let parent = parent.bind(py).cast::<RustComponent>()?;
            parent
                .borrow_mut()
                .children
                .push(slf.as_any().clone().unbind());
        }
        Ok(())
    }

    fn __iadd__(slf: &Bound<'_, Self>, other: &Bound<'_, PyAny>) -> PyResult<()> {
        slf.borrow_mut().children.push(other.clone().unbind());
        Ok(())
    }

    #[classmethod]
    fn __class_getitem__(cls: &Bound<'_, PyType>, key: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = cls.py();
        let type_ptr = cls.as_type_ptr() as usize;
        let metadata = class_metadata_for_type(cls)?;
        class_getitem_for_metadata(py, type_ptr, &metadata, key)
    }

    fn __getitem__(slf: &Bound<'_, Self>, children: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = slf.py();
        let (type_ptr, kind, args, kwargs, extra) = {
            let borrowed = slf.borrow();
            if !borrowed.children.is_empty() {
                return Err(PyValueError::new_err(
                    "Component already has children, use the += operator if you want to add more.",
                ));
            }
            let extra = borrowed
                .extra
                .as_ref()
                .and_then(|e| e.original_kwargs.as_ref())
                .map(|orig| {
                    Box::new(ComponentExtra {
                        bound_args: None,
                        original_kwargs: Some(clone_kwarg_vec(py, orig)),
                        parent: None,
                        user_instance: None,
                    })
                });
            (
                borrowed.type_ptr,
                borrowed.kind,
                clone_args(py, &borrowed.args),
                borrowed.kwargs.clone_ref(py),
                extra,
            )
        };
        let list_only = with_class_metadata_by_ptr(type_ptr, slf, |m| m.list_only)?;

        let child_items = children_from_value(children)?;
        validate_list_children_flag(py, list_only, child_items.as_slice())?;

        Ok(RustComponent {
            type_ptr,
            kind,
            args,
            kwargs,
            children: child_items,
            extra,
        })
    }

    fn _replace_children(&mut self, children: &Bound<'_, PyTuple>) -> PyResult<()> {
        let collected: Children = children.iter_borrowed().map(|b| b.to_owned().unbind()).collect();
        self.children = InlineChildren::from_vec(collected);
        Ok(())
    }

    fn __repr__(slf: &Bound<'_, Self>) -> PyResult<String> {
        let props = build_props_dict(slf)?;
        let proplist = if props.is_empty() {
            String::new()
        } else {
            let mut pieces = Vec::with_capacity(props.len());
            for (key, value) in props.iter() {
                let key_str: String = key.extract()?;
                let value_repr: String = value.repr()?.extract()?;
                pieces.push(format!("{key_str}={value_repr}"));
            }
            pieces.join(", ")
        };
        let type_ptr = slf.borrow().type_ptr;
        let class_name = with_class_metadata_by_ptr(type_ptr, slf, |m| m.class_name.clone())?;
        Ok(format!("<{class_name}({proplist})>"))
    }

    fn __iter__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        let type_ptr = slf.borrow().type_ptr;
        let class_name = with_class_metadata_by_ptr(type_ptr, slf, |m| m.class_name.clone())?;
        Err(PyTypeError::new_err(format!(
            "{class_name} object is not iterable"
        )))
    }

    fn __str__(slf: &Bound<'_, Self>) -> PyResult<Py<PyAny>> {
        render_instance(slf)
    }

    fn __eq__(slf: &Bound<'_, Self>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if !other.is_instance_of::<RustComponent>() {
            return Ok(slf.py().NotImplemented());
        }

        let other_component = other.cast::<RustComponent>()?;
        let result = if slf.borrow().kind == ComponentKind::Void
            && other_component.borrow().kind == ComponentKind::Void
        {
            let self_tp = slf.borrow().type_ptr;
            let other_tp = other_component.borrow().type_ptr;
            let self_name = with_class_metadata_by_ptr(self_tp, slf, |m| m.name.clone())?;
            let other_name =
                with_class_metadata_by_ptr(other_tp, other_component, |m| m.name.clone())?;
            let self_kwargs = RustComponent::_original_kwargs(slf)?;
            let other_kwargs = RustComponent::_original_kwargs(other_component)?;
            self_name == other_name
                && self_kwargs
                    .bind(other.py())
                    .eq(other_kwargs.bind(other.py()))?
        } else {
            let self_str = render_instance(slf)?;
            let other_str = render_instance(other_component)?;
            self_str.bind(other.py()).eq(other_str.bind(other.py()))?
        };
        Ok(result
            .into_pyobject(slf.py())?
            .to_owned()
            .into_any()
            .unbind())
    }

    fn __mul__(slf: &Bound<'_, Self>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if !other.is_instance_of::<PyInt>() {
            return Ok(slf.py().NotImplemented());
        }
        let count: isize = other.extract()?;
        let rendered = render_instance(slf)?;
        let rendered = rendered.bind(slf.py());
        rendered.mul(count).map(Bound::unbind)
    }
}

fn class_getitem_for_metadata(
    py: Python<'_>,
    type_ptr: usize,
    metadata: &Arc<ClassMetadata>,
    key: &Bound<'_, PyAny>,
) -> PyResult<RustComponent> {
    let child_items = children_from_value(key)?;
    validate_list_children_flag(py, metadata.list_only, child_items.as_slice())?;

    if metadata.attributes.is_none() && can_bind_element_arguments_direct(metadata) {
        return Ok(RustComponent {
            type_ptr,
            kind: metadata.kind,
            args: Args::new(),
            kwargs: InlineKwargs::Empty,
            children: child_items,
            extra: None,
        });
    }

    let (args, kwargs, original_kwargs) = if can_bind_element_arguments_direct(metadata) {
        bind_element_arguments_direct(py, metadata, None, None)?
    } else {
        let (args, kwargs) = bind_zero_arguments_without_kwargs(py, &metadata.signature)?;
        (args, kwargs, None)
    };

    let extra = original_kwargs.map(|orig| {
        Box::new(ComponentExtra {
            bound_args: None,
            original_kwargs: Some(orig),
            parent: None,
            user_instance: None,
        })
    });

    Ok(RustComponent {
        type_ptr,
        kind: metadata.kind,
        args,
        kwargs: InlineKwargs::from_vec(kwargs),
        children: child_items,
        extra,
    })
}

#[inline]
fn try_build_fast_component_from_cache(
    py: Python<'_>,
    type_ptr: usize,
    args: &Bound<'_, PyTuple>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Option<RustComponent>> {
    CLASS_CACHE_INDEX.with(|cache| {
        let cache = cache.borrow();
        let Some(entry) = cache[class_metadata_cache_slot(type_ptr)].as_ref() else {
            return Ok(None);
        };
        if entry.type_ptr != type_ptr {
            return Ok(None);
        }
        let metadata = &entry.metadata;

        if can_bind_element_arguments_direct(metadata) && metadata.attributes.is_none() {
            if !args.is_empty() {
                return Err(PyTypeError::new_err("too many positional arguments"));
            }
            let Some(kwargs_dict) = kwargs else {
                return Ok(Some(RustComponent {
                    type_ptr,
                    kind: metadata.kind,
                    args: Args::new(),
                    kwargs: InlineKwargs::Empty,
                    children: InlineChildren::Empty,
                    extra: None,
                }));
            };
            if let Some(attrs) = try_bind_element_kwargs_fast(py, metadata, kwargs_dict)? {
                return Ok(Some(RustComponent {
                    type_ptr,
                    kind: metadata.kind,
                    args: Args::new(),
                    kwargs: attrs,
                    children: InlineChildren::Empty,
                    extra: None,
                }));
            }
            return Ok(None);
        }

        if matches!(metadata.kind, ComponentKind::Func | ComponentKind::Class) {
            if kwargs.is_none() {
                if let Some((bound_args, bound_kwargs, _)) =
                    bind_arguments_exact_positionals(py, &metadata.signature, args)
                {
                    return Ok(Some(RustComponent {
                        type_ptr,
                        kind: metadata.kind,
                        args: bound_args,
                        kwargs: InlineKwargs::from_vec(bound_kwargs),
                        children: InlineChildren::Empty,
                        extra: None,
                    }));
                }
            } else if let Some(kwargs_dict) = kwargs {
                if args.is_empty() && metadata.signature.all_pos_or_kw_no_varkw {
                    if let Some((bound_args, bound_kwargs, _)) =
                        bind_arguments_in_keyword_order(py, &metadata.signature, kwargs_dict)
                    {
                        return Ok(Some(RustComponent {
                            type_ptr,
                            kind: metadata.kind,
                            args: bound_args,
                            kwargs: InlineKwargs::from_vec(bound_kwargs),
                            children: InlineChildren::Empty,
                            extra: None,
                        }));
                    }
                }
            }
        }

        Ok(None)
    })
}

#[inline]
fn try_bind_element_kwargs_fast(
    py: Python<'_>,
    metadata: &ClassMetadata,
    kwargs: &Bound<'_, PyDict>,
) -> PyResult<Option<InlineKwargs>> {
    let n = kwargs.len();
    if n == 0 {
        return Ok(Some(InlineKwargs::Empty));
    }
    let mut attrs = if n > 1 { Kwargs::with_capacity(n) } else { Kwargs::new() };
    let mut single_pair: Option<(Py<PyString>, Py<PyAny>)> = None;
    let class_attr_ptr = CLASS_ATTR_NAME.get(py).map(Py::as_ptr);
    let none_ptr = NONE_PTR.get(py).copied();
    for (key, value) in kwargs.iter() {
        let Ok(key_py) = key.cast_exact::<PyString>() else {
            return Ok(None);
        };
        let owned;
        let key_str = if let Ok(s) = key_py.to_str() {
            s
        } else {
            owned = key_py.to_string_lossy();
            owned.as_ref()
        };
        if is_python_keyword(key_str) {
            return Err(PySyntaxError::new_err(format!(
                "keyword: {key_str:?} cannot be used as argument name in compone.{}, use an underscore at the end instead",
                metadata.name
            )));
        }
        let is_class =
            class_attr_ptr.is_some_and(|p| key.as_ptr() == p) || key_str == "class_";
        let bound_val = if metadata.html && is_class {
            if none_ptr.is_some_and(|p| value.as_ptr() as usize == p) || value.is_none() {
                py.None()
            } else if value.is_exact_instance_of::<PyString>() {
                parse_html_class_value(py, &value)?.unwrap_or_else(|| py.None())
            } else {
                // Might execute Python code (e.g. custom iterable), bail out of CLASS_CACHE_INDEX borrow.
                return Ok(None);
            }
        } else {
            value.unbind()
        };
        let pair = (key_py.clone().unbind(), bound_val);
        if n == 1 {
            single_pair = Some(pair);
        } else {
            attrs.push(pair);
        }
    }
    Ok(Some(match single_pair {
        Some(pair) => InlineKwargs::One([pair]),
        None => InlineKwargs::Many(Box::new(attrs)),
    }))
}

fn build_component_from_tuple_dict(
    py: Python<'_>,
    cls: &Bound<'_, PyAny>,
    type_ptr: usize,
    metadata: Arc<ClassMetadata>,
    args: &Bound<'_, PyTuple>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<RustComponent> {
    let (bound_args, bound_kwargs, original_kwargs) =
        if can_bind_element_arguments_direct(&metadata) {
            bind_element_arguments_direct(py, &metadata, Some(args), kwargs)?
        } else if kwargs.is_none()
            && matches!(metadata.kind, ComponentKind::Func | ComponentKind::Class)
        {
            if let Some(bound) = bind_arguments_exact_positionals(py, &metadata.signature, args) {
                bound
            } else {
                let (args, kwargs) = bind_arguments_without_kwargs(py, &metadata.signature, args)?;
                (args, kwargs, None)
            }
        } else if let Some(kwargs_dict) = kwargs {
            if let Some(bound) =
                bind_arguments_exact_keywords(py, &metadata.signature, args, kwargs_dict)?
            {
                bound
            } else {
                let prepared_kwargs = prepare_init_kwargs_for_metadata(py, kwargs, &metadata)?;
                if contains_python_keyword(&prepared_kwargs)? {
                    let keyword_func = keyword_check_target_for_cls(cls, &metadata)?;
                    check_keywords(&keyword_func, Some(&prepared_kwargs))?;
                }
                let (args, kwargs) =
                    bind_arguments_rust(py, &metadata.signature, args, &prepared_kwargs)?;

                let original_kwargs = if matches!(
                    metadata.kind,
                    ComponentKind::Element | ComponentKind::Void
                ) {
                    Some(extract_string_dict_items(py, &prepared_kwargs)?)
                } else {
                    None
                };
                (args, kwargs, original_kwargs)
            }
        } else {
            let prepared_kwargs = prepare_init_kwargs_for_metadata(py, kwargs, &metadata)?;
            let (args, kwargs) =
                bind_arguments_rust(py, &metadata.signature, args, &prepared_kwargs)?;
            let original_kwargs = if matches!(
                metadata.kind,
                ComponentKind::Element | ComponentKind::Void
            ) {
                Some(extract_string_dict_items(py, &prepared_kwargs)?)
            } else {
                None
            };
            (args, kwargs, original_kwargs)
        };

    let extra = original_kwargs.map(|orig| {
        Box::new(ComponentExtra {
            bound_args: None,
            original_kwargs: Some(orig),
            parent: None,
            user_instance: None,
        })
    });

    Ok(RustComponent {
        type_ptr,
        kind: metadata.kind,
        args: bound_args,
        kwargs: InlineKwargs::from_vec(bound_kwargs),
        children: InlineChildren::Empty,
        extra,
    })
}

#[inline]
fn can_bind_element_arguments_direct(metadata: &ClassMetadata) -> bool {
    matches!(metadata.kind, ComponentKind::Element | ComponentKind::Void)
}

fn bind_element_arguments_direct(
    py: Python<'_>,
    metadata: &ClassMetadata,
    args: Option<&Bound<'_, PyTuple>>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<InitBoundState> {
    if let Some(args) = args {
        if !args.is_empty() {
            return Err(PyTypeError::new_err("too many positional arguments"));
        }
    }

    let mut attrs = Kwargs::with_capacity(kwargs.map_or(0, |kwargs| kwargs.len()));
    if let Some(kwargs) = kwargs {
        let class_attr_ptr = CLASS_ATTR_NAME.get(py).map(Py::as_ptr);
        for (key, value) in kwargs.iter() {
            let key_py = key.cast::<PyString>()?;
            let owned;
            let key_str = if let Ok(s) = key_py.to_str() {
                s
            } else {
                owned = key_py.to_string_lossy();
                owned.as_ref()
            };
            if is_python_keyword(key_str) {
                return Err(PySyntaxError::new_err(format!(
                    "keyword: {key_str:?} cannot be used as argument name in compone.{}, use an underscore at the end instead",
                    metadata.name
                )));
            }
            let is_class =
                class_attr_ptr.is_some_and(|p| key.as_ptr() == p) || key_str == "class_";
            let value = if metadata.html && is_class {
                parse_html_class_value(py, &value)?.unwrap_or_else(|| py.None())
            } else {
                value.unbind()
            };
            attrs.push((key_py.clone().unbind(), value));
        }
    }

    if let Some(default_attrs) = &metadata.attributes {
        merge_default_attributes_from_obj(py, &mut attrs, default_attrs)?;
    }

    Ok((Args::new(), attrs, None))
}

fn merge_default_attributes_from_obj(
    py: Python<'_>,
    attrs: &mut Kwargs,
    default_attrs: &Py<PyAny>,
) -> PyResult<()> {
    let default_attrs = default_attrs.bind(py);
    if let Ok(default_attrs) = default_attrs.cast::<PyDict>() {
        for (key, value) in default_attrs.iter() {
            let key_py: Py<PyString> = key.cast::<PyString>()?.clone().unbind();
            merge_default_attribute(py, attrs, key_py, value.unbind());
        }
    } else {
        for item in default_attrs.call_method0("items")?.try_iter()? {
            let item = item?;
            let pair = item.cast::<PyTuple>()?;
            let key_py: Py<PyString> = pair.get_item(0)?.cast::<PyString>()?.clone().unbind();
            merge_default_attribute(py, attrs, key_py, pair.get_item(1)?.unbind());
        }
    }
    Ok(())
}

fn merge_default_attribute(
    py: Python<'_>,
    attrs: &mut Kwargs,
    key: Py<PyString>,
    value: Py<PyAny>,
) {
    let key_ptr = key.as_ptr();
    let key_str = key.bind(py).to_str().ok();
    if let Some((_, current)) = attrs.iter_mut().find(|(name, _)| {
        if name.as_ptr() == key_ptr {
            return true;
        }
        match (name.bind(py).to_str().ok(), key_str) {
            (Some(a), Some(b)) => a == b,
            _ => name.bind(py).as_any().eq(key.bind(py)).unwrap_or(false),
        }
    }) {
        *current = value;
    } else {
        attrs.push((key, value));
    }
}

fn can_parse_direct_html_class(value: &Bound<'_, PyAny>) -> bool {
    if value.is_none() || value.cast::<PyString>().is_ok() {
        return true;
    }

    if let Ok(tuple) = value.cast::<PyTuple>() {
        return tuple
            .iter_borrowed()
            .all(|item| item.is_none() || item.cast::<PyString>().is_ok());
    }

    if let Ok(list) = value.cast::<PyList>() {
        return list
            .iter()
            .all(|item| item.is_none() || item.cast::<PyString>().is_ok());
    }

    if let Ok(dict) = value.cast::<PyDict>() {
        return dict
            .iter()
            .all(|(key, _)| key.cast::<PyString>().is_ok());
    }

    false
}

fn parse_html_class_value(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
) -> PyResult<Option<Py<PyAny>>> {
    if value.is_none() {
        return Ok(None);
    }
    if value.is_exact_instance_of::<PyString>() {
        let s_obj = value.cast::<PyString>()?;
        if let Ok(s) = s_obj.to_str() {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if !trimmed.bytes().any(|b| b.is_ascii_whitespace()) && trimmed.len() == s.len() {
                return Ok(Some(PyList::new(py, [value])?.unbind().into_any()));
            }
            let mut pieces: SmallVec<[&str; 4]> = SmallVec::new();
            for piece in s.split_whitespace() {
                if !pieces.iter().any(|&item| item == piece) {
                    pieces.push(piece);
                }
            }
            if pieces.is_empty() {
                return Ok(None);
            }
            return Ok(Some(PyList::new(py, pieces)?.unbind().into_any()));
        }
    }

    let parsed = if let Ok(tuple) = value.cast::<PyTuple>() {
        let mut parsed = Vec::new();
        if collect_direct_html_class_sequence(
            tuple.iter_borrowed().map(|b| b.to_owned()),
            &mut parsed,
        )? {
            parsed
        } else {
            parse_dynamic_html_classes(py, value)?
        }
    } else if let Ok(list) = value.cast::<PyList>() {
        let mut parsed = Vec::new();
        if collect_direct_html_class_sequence(list.iter(), &mut parsed)? {
            parsed
        } else {
            parse_dynamic_html_classes(py, value)?
        }
    } else if can_parse_direct_html_class(value) {
        let mut parsed = Vec::new();
        collect_direct_html_classes(value, &mut parsed)?;
        parsed
    } else {
        parse_dynamic_html_classes(py, value)?
    };
    if parsed.is_empty() {
        return Ok(None);
    }
    Ok(Some(PyList::new(py, parsed)?.unbind().into_any()))
}

fn collect_direct_html_class_sequence<'py>(
    values: impl Iterator<Item = Bound<'py, PyAny>>,
    parsed: &mut Vec<String>,
) -> PyResult<bool> {
    for value in values {
        if value.is_none() {
            continue;
        }
        let Ok(string) = value.cast::<PyString>() else {
            return Ok(false);
        };
        push_class_pieces(&string.to_string_lossy(), parsed);
    }
    Ok(true)
}

#[cold]
#[inline(never)]
fn parse_dynamic_html_classes(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
) -> PyResult<Vec<String>> {
    let args = PyTuple::new(py, [value])?;
    classes(&args)
}

fn collect_direct_html_classes(
    value: &Bound<'_, PyAny>,
    parsed: &mut Vec<String>,
) -> PyResult<()> {
    if value.is_none() {
        return Ok(());
    }

    if let Ok(string) = value.cast::<PyString>() {
        push_class_pieces(&string.to_string_lossy(), parsed);
        return Ok(());
    }

    if !value.is_truthy()? {
        return Ok(());
    }

    if let Ok(tuple) = value.cast::<PyTuple>() {
        for item in tuple.iter_borrowed() {
            collect_direct_html_classes(&item, parsed)?;
        }
        return Ok(());
    }

    if let Ok(list) = value.cast::<PyList>() {
        for item in list.iter() {
            collect_direct_html_classes(&item, parsed)?;
        }
        return Ok(());
    }

    if let Ok(dict) = value.cast::<PyDict>() {
        for (class_name, enabled) in dict.iter() {
            if enabled.is_truthy()? {
                let class_name = class_name.cast::<PyString>()?;
                let class_name = class_name.to_string_lossy();
                let class_name = class_name.trim();
                if !class_name.is_empty() && !parsed.iter().any(|item| item == class_name) {
                    parsed.push(class_name.to_owned());
                }
            }
        }
    }

    Ok(())
}

fn push_class_pieces(value: &str, parsed: &mut Vec<String>) {
    for piece in value.split_whitespace() {
        if !parsed.iter().any(|item| item == piece) {
            parsed.push(piece.to_owned());
        }
    }
}

fn prepare_init_kwargs_for_metadata<'py>(
    py: Python<'py>,
    kwargs: Option<&Bound<'py, PyDict>>,
    metadata: &ClassMetadata,
) -> PyResult<Bound<'py, PyDict>> {
    let prepared = PyDict::new(py);
    if let Some(kwargs) = kwargs {
        for (key, value) in kwargs.iter() {
            prepared.set_item(key, value)?;
        }
    }

    if matches!(metadata.kind, ComponentKind::Element | ComponentKind::Void) {
        if metadata.html {
            parse_html_class(&prepared)?;
        }
        if let Some(attrs) = &metadata.attributes {
            attrs_to_dict(attrs.bind(py), &prepared)?;
        }
    }
    Ok(prepared)
}

fn prepare_append_kwargs<'py>(
    slf: &Bound<'py, RustComponent>,
    kwargs: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let py = slf.py();
    let prepared = PyDict::new(py);
    for (key, value) in kwargs.iter() {
        prepared.set_item(key, value)?;
    }
    let is_html_elem = {
        let borrowed = slf.borrow();
        matches!(borrowed.kind, ComponentKind::Element | ComponentKind::Void)
            && with_class_metadata_by_ptr(borrowed.type_ptr, slf, |m| m.html)?
    };
    if is_html_elem {
        parse_html_class(&prepared)?;
    }
    Ok(prepared)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    PosOnly,
    PosOrKw,
    KwOnly,
    VarKw,
}

struct ParamSpec {
    name: String,
    py_name: Py<PyString>,
    kind: ParamKind,
    default: Option<Py<PyAny>>,
}

struct SignatureSpec {
    params: Vec<ParamSpec>,
    positional_args: Vec<String>,
    var_keyword: Option<String>,
    all_required_positional: bool,
    all_pos_or_kw_no_varkw: bool,
}

struct ClassMetadata {
    _cls_owner: Py<PyType>,
    kind: ComponentKind,
    name: Arc<str>,
    class_name: Arc<str>,
    html: bool,
    list_only: bool,
    pass_children: bool,
    children_positional_index: Option<usize>,
    positional_args: Arc<[String]>,
    positional_py_args: Arc<[Py<PyString>]>,
    signature: SignatureSpec,
    func: Option<Py<PyAny>>,
    user_class: Option<Py<PyAny>>,
    attributes: Option<Py<PyAny>>,
}

struct RenderedCacheEntry {
    rendered: String,
    safe: Py<PyAny>,
}

enum FlatKeyOp {
    None,
    Bool(bool),
    Identity(usize),
    List(u32),
    Tuple(u32),
    Dict(u32),
    ListOfIdentities {
        start: u32,
        len: u16,
    },
    TupleOfIdentities {
        start: u32,
        len: u16,
    },
    DictOfIdentities {
        start: u32,
        len: u16,
    },
    Component {
        type_ptr: usize,
        nargs: u16,
        nkwargs: u16,
        nchildren: u16,
    },
    KwName(u32),
    Slow(u32),
}

enum SlowCacheValue {
    Int(String),
    Int64(i64),
    Float(String),
    Str(String),
    SafeStr(String),
}

enum FastArgMatcher {
    Identity(usize),
    SnapshotEq(Py<PyAny>),
}

enum FastKeyMatch {
    PureIdentity {
        args: SmallVec<[usize; 4]>,
        children: SmallVec<[usize; 2]>,
    },
    SnapshotArgs {
        args: SmallVec<[FastArgMatcher; 4]>,
        children: SmallVec<[usize; 2]>,
    },
    General,
}

struct FlatRenderCacheKey {
    fingerprint: u64,
    type_ptr: usize,
    nargs: u16,
    nkwargs: u16,
    nchildren: u16,
    has_slow: bool,
    fast_match: FastKeyMatch,
    ops: Box<[FlatKeyOp]>,
    ptr_pool: Box<[usize]>,
    _owners: Box<[Py<PyAny>]>,
    kw_names: Box<[Py<PyString>]>,
    slow_values: Box<[SlowCacheValue]>,
}

impl PartialEq for FlatRenderCacheKey {
    fn eq(&self, other: &Self) -> bool {
        if self.fingerprint != other.fingerprint
            || self.type_ptr != other.type_ptr
            || self.nargs != other.nargs
            || self.nkwargs != other.nkwargs
            || self.nchildren != other.nchildren
            || self.has_slow != other.has_slow
            || self.ops.len() != other.ops.len()
        {
            return false;
        }
        for (a, b) in self.ops.iter().zip(other.ops.iter()) {
            let eq = match (a, b) {
                (FlatKeyOp::None, FlatKeyOp::None) => true,
                (FlatKeyOp::Bool(x), FlatKeyOp::Bool(y)) => x == y,
                (FlatKeyOp::Identity(x), FlatKeyOp::Identity(y)) => x == y,
                (FlatKeyOp::List(x), FlatKeyOp::List(y)) => x == y,
                (FlatKeyOp::Tuple(x), FlatKeyOp::Tuple(y)) => x == y,
                (FlatKeyOp::Dict(x), FlatKeyOp::Dict(y)) => x == y,
                (
                    FlatKeyOp::ListOfIdentities { start: sa, len: la },
                    FlatKeyOp::ListOfIdentities { start: sb, len: lb },
                )
                | (
                    FlatKeyOp::TupleOfIdentities { start: sa, len: la },
                    FlatKeyOp::TupleOfIdentities { start: sb, len: lb },
                ) => {
                    la == lb
                        && self.ptr_pool[*sa as usize..*sa as usize + *la as usize]
                            == other.ptr_pool[*sb as usize..*sb as usize + *lb as usize]
                }
                (
                    FlatKeyOp::DictOfIdentities { start: sa, len: la },
                    FlatKeyOp::DictOfIdentities { start: sb, len: lb },
                ) => {
                    la == lb
                        && self.ptr_pool[*sa as usize..*sa as usize + *la as usize * 2]
                            == other.ptr_pool[*sb as usize..*sb as usize + *lb as usize * 2]
                }
                (
                    FlatKeyOp::Component {
                        type_ptr: ta,
                        nargs: na,
                        nkwargs: ka,
                        nchildren: ca,
                    },
                    FlatKeyOp::Component {
                        type_ptr: tb,
                        nargs: nb,
                        nkwargs: kb,
                        nchildren: cb,
                    },
                ) => ta == tb && na == nb && ka == kb && ca == cb,
                (FlatKeyOp::KwName(ia), FlatKeyOp::KwName(ib)) => {
                    let ka = &self.kw_names[*ia as usize];
                    let kb = &other.kw_names[*ib as usize];
                    ka.as_ptr() == kb.as_ptr()
                        || Python::attach(|py| {
                            ka.bind(py).to_str().ok() == kb.bind(py).to_str().ok()
                        })
                }
                (FlatKeyOp::Slow(ia), FlatKeyOp::Slow(ib)) => {
                    match (&self.slow_values[*ia as usize], &other.slow_values[*ib as usize]) {
                        (SlowCacheValue::Int(x), SlowCacheValue::Int(y)) => x == y,
                        (SlowCacheValue::Int64(x), SlowCacheValue::Int64(y)) => x == y,
                        (SlowCacheValue::Float(x), SlowCacheValue::Float(y)) => x == y,
                        (SlowCacheValue::Str(x), SlowCacheValue::Str(y)) => x == y,
                        (SlowCacheValue::SafeStr(x), SlowCacheValue::SafeStr(y)) => x == y,
                        _ => false,
                    }
                }
                _ => false,
            };
            if !eq {
                return false;
            }
        }
        true
    }
}

struct CacheKeyHasher(u64);

impl Default for CacheKeyHasher {
    fn default() -> Self {
        Self(0x517c_c1b7_2722_0a95)
    }
}

impl CacheKeyHasher {
    #[inline]
    fn mix(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(7) ^ value).wrapping_mul(0x9e37_79b1_85eb_ca87);
    }
}

impl Hasher for CacheKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.mix(u64::from_ne_bytes(
                chunk.try_into().expect("chunk must contain eight bytes"),
            ));
        }
        let remainder = chunks.remainder();
        if !remainder.is_empty() {
            let mut value = 0_u64;
            for (index, byte) in remainder.iter().enumerate() {
                value |= u64::from(*byte) << (index * 8);
            }
            self.mix(value);
        }
        self.mix(bytes.len() as u64);
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.mix(u64::from(value));
    }

    #[inline]
    fn write_i64(&mut self, value: i64) {
        self.mix(value as u64);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.mix(value as u64);
    }
}

impl SignatureSpec {
    fn from_class(cls: &Bound<'_, PyType>) -> PyResult<Self> {
        let py = cls.py();
        let specs = cls.getattr("_param_specs")?;
        let mut params = Vec::new();
        let mut positional_args = Vec::new();
        let mut var_keyword = None;
        for item in specs.try_iter()? {
            let item = item?;
            let item = item.cast::<PyTuple>()?;
            let name: String = item.get_item(0)?.extract()?;
            let py_name = PyString::intern(py, &name).unbind();
            let kind_code: u8 = item.get_item(1)?.extract()?;
            let has_default: bool = item.get_item(2)?.extract()?;
            let default = if has_default {
                Some(item.get_item(3)?.clone().unbind())
            } else {
                None
            };
            let kind = match kind_code {
                0 => ParamKind::PosOnly,
                1 => ParamKind::PosOrKw,
                2 => ParamKind::KwOnly,
                _ => ParamKind::VarKw,
            };
            if matches!(kind, ParamKind::PosOnly | ParamKind::PosOrKw) {
                positional_args.push(name.clone());
            }
            if kind == ParamKind::VarKw {
                var_keyword = Some(name.clone());
            }
            params.push(ParamSpec {
                name,
                py_name,
                kind,
                default: default.map(|default| default.clone_ref(py)),
            });
        }
        let all_required_positional = params.iter().all(|param| {
            matches!(param.kind, ParamKind::PosOnly | ParamKind::PosOrKw) && param.default.is_none()
        });
        let all_pos_or_kw_no_varkw = var_keyword.is_none()
            && !params
                .iter()
                .any(|param| matches!(param.kind, ParamKind::PosOnly | ParamKind::VarKw));
        Ok(Self {
            params,
            positional_args,
            var_keyword,
            all_required_positional,
            all_pos_or_kw_no_varkw,
        })
    }
}

#[cold]
fn clear_type_dependent_caches() {
    CLASS_CACHE_INDEX.with(|cache| {
        for entry in cache.borrow_mut().iter_mut() {
            *entry = None;
        }
    });
    EMPTY_RENDER_CACHE.with(|cache| {
        for entry in cache.borrow_mut().iter_mut() {
            *entry = None;
        }
    });
    RENDER_CACHE.with(|cache| cache.borrow_mut().clear());
    RENDER_CACHE_COUNT.with(|count| count.set(0));
    RENDER_CACHE_BLOOM.with(|bloom| bloom.borrow_mut().fill(0));
    LAST_RENDER_CACHE.with(|cache| {
        for entry in cache.borrow_mut().iter_mut() {
            *entry = None;
        }
    });
    RENDER_CACHE_ADMISSION_BLOOM.with(|bloom| bloom.borrow_mut().fill(0));
}

#[inline]
fn with_class_metadata_by_ptr<F, R>(
    type_ptr: usize,
    fallback: &Bound<'_, RustComponent>,
    f: F,
) -> PyResult<R>
where
    F: FnOnce(&ClassMetadata) -> R,
{
    let mut f_opt = Some(f);
    if let Some(res) = CLASS_CACHE_INDEX.with(|cache| {
        let cache = cache.borrow();
        let cached = cache[class_metadata_cache_slot(type_ptr)].as_ref()?;
        if cached.type_ptr == type_ptr {
            f_opt.take().map(|func| func(&cached.metadata))
        } else {
            None
        }
    }) {
        return Ok(res);
    }
    if let Some(metadata) = CLASS_CACHE.with(|cache| cache.borrow().get(&type_ptr).cloned()) {
        CLASS_CACHE_INDEX.with(|cache| {
            cache.borrow_mut()[class_metadata_cache_slot(type_ptr)] =
                Some(ClassMetadataCacheEntry {
                    type_ptr,
                    metadata: metadata.clone(),
                });
        });
        return Ok(f_opt.expect("closure must not be consumed")(&metadata));
    }
    let cls = fallback.as_any().get_type();
    if cls.as_type_ptr() as usize == type_ptr {
        let metadata = class_metadata_for_type(&cls)?;
        return Ok(f_opt.expect("closure must not be consumed")(&metadata));
    }
    Err(PyAttributeError::new_err(
        "component class metadata missing from cache",
    ))
}

#[inline]
fn class_metadata_cache_slot(type_ptr: usize) -> usize {
    (type_ptr >> 4) & (CLASS_METADATA_CACHE_SLOTS - 1)
}

fn class_metadata_for_type(cls: &Bound<'_, PyType>) -> PyResult<Arc<ClassMetadata>> {
    let type_addr = cls.as_type_ptr() as usize;
    if let Some(metadata) = CLASS_CACHE_INDEX.with(|cache| {
        let cache = cache.borrow();
        let cached = cache[class_metadata_cache_slot(type_addr)].as_ref()?;
        (cached.type_ptr == type_addr).then(|| cached.metadata.clone())
    }) {
        return Ok(metadata);
    }

    let metadata = if let Some(metadata) =
        CLASS_CACHE.with(|cache| cache.borrow().get(&type_addr).cloned())
    {
        metadata
    } else {
        let metadata = Arc::new(ClassMetadata::from_type(cls)?);
        let cleared = CLASS_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            let cleared = cache.len() >= MAX_CLASS_CACHE_ENTRIES;
            if cleared {
                cache.clear();
            }
            cache.insert(type_addr, metadata.clone());
            cleared
        });
        if cleared {
            clear_type_dependent_caches();
        }
        metadata
    };
    CLASS_CACHE_INDEX.with(|cache| {
        cache.borrow_mut()[class_metadata_cache_slot(type_addr)] =
            Some(ClassMetadataCacheEntry {
                type_ptr: type_addr,
                metadata: metadata.clone(),
            });
    });
    Ok(metadata)
}

impl ClassMetadata {
    fn from_type(cls: &Bound<'_, PyType>) -> PyResult<Self> {
        let py = cls.py();
        let kind_string: String = cls.getattr("_kind")?.extract()?;
        let kind = ComponentKind::from_str(&kind_string);
        let name = match cls.getattr("_name") {
            Ok(name) if !name.is_none() => Arc::from(name.extract::<String>()?),
            _ => Arc::from(""),
        };
        let class_name: Arc<str> = Arc::from(cls.name()?.to_string_lossy().into_owned());
        let html = match cls.getattr("_html") {
            Ok(value) => value.extract()?,
            Err(_) => false,
        };
        let list_only = match cls.getattr("_list_only") {
            Ok(value) => value.extract()?,
            Err(_) => false,
        };
        let pass_children = match cls.getattr("_pass_children") {
            Ok(value) => value.extract()?,
            Err(_) => false,
        };
        let children_positional_index = match cls.getattr("_children_positional_index") {
            Ok(value) if !value.is_none() => Some(value.extract()?),
            _ => None,
        };
        let signature = SignatureSpec::from_class(cls)?;
        let positional_args: Arc<[String]> = Arc::from(signature.positional_args.clone());
        let positional_py_args: Arc<[Py<PyString>]> = signature
            .positional_args
            .iter()
            .map(|name| PyString::intern(py, name).unbind())
            .collect::<Vec<_>>()
            .into();
        let func = match cls.getattr("_func") {
            Ok(value) if !value.is_none() => Some(value.unbind()),
            _ => None,
        };
        let user_class = match cls.getattr("_user_class") {
            Ok(value) if !value.is_none() => Some(value.unbind()),
            _ => None,
        };
        let attributes = match cls.getattr("_attributes") {
            Ok(value) if !value.is_none() => Some(value.unbind()),
            _ => None,
        };
        Ok(Self {
            _cls_owner: cls.clone().unbind(),
            kind,
            name,
            class_name,
            html,
            list_only,
            pass_children,
            children_positional_index,
            positional_args,
            positional_py_args,
            signature,
            func,
            user_class,
            attributes,
        })
    }
}

fn extract_string_dict_items(py: Python<'_>, dict: &Bound<'_, PyDict>) -> PyResult<Kwargs> {
    let mut items = Kwargs::with_capacity(dict.len());
    for (key, value) in dict.iter() {
        let key_py = key.cast::<PyString>()?.clone().unbind();
        items.push((key_py, value.unbind()));
    }
    let _ = py;
    Ok(items)
}

type BoundState = (Args, Kwargs);

type InitBoundState = (Args, Kwargs, Option<Kwargs>);

#[inline]
fn bind_arguments_exact_positionals(
    _py: Python<'_>,
    signature: &SignatureSpec,
    args: &Bound<'_, PyTuple>,
) -> Option<InitBoundState> {
    if !signature.all_required_positional || args.len() != signature.params.len() {
        return None;
    }

    let bound_args = args.iter_borrowed().map(|item| item.to_owned().unbind()).collect();
    Some((bound_args, Kwargs::new(), None))
}

fn bind_arguments_exact_keywords(
    py: Python<'_>,
    signature: &SignatureSpec,
    args: &Bound<'_, PyTuple>,
    kwargs: &Bound<'_, PyDict>,
) -> PyResult<Option<InitBoundState>> {
    if !args.is_empty() || !signature.all_pos_or_kw_no_varkw {
        return Ok(None);
    }

    if let Some(bound) = bind_arguments_in_keyword_order(py, signature, kwargs) {
        return Ok(Some(bound));
    }

    let mut found = 0;
    let mut bound_args = Args::new();
    let mut bound_kwargs = Kwargs::with_capacity(
        signature
            .params
            .len()
            .saturating_sub(signature.positional_args.len()),
    );
    for param in &signature.params {
        let value = match kwargs.get_item(&param.py_name)? {
            Some(value) => {
                found += 1;
                value.unbind()
            }
            None => match &param.default {
                Some(default) => default.clone_ref(py),
                None => {
                    return Err(PyTypeError::new_err(format!(
                        "missing a required argument: '{}'",
                        param.name
                    )))
                }
            },
        };

        match param.kind {
            ParamKind::PosOrKw => bound_args.push(value),
            ParamKind::KwOnly => bound_kwargs.push((param.py_name.clone_ref(py), value)),
            ParamKind::PosOnly | ParamKind::VarKw => unreachable!(),
        }
    }

    if found != kwargs.len() {
        for key in kwargs.keys() {
            let key: String = key.extract()?;
            if is_python_keyword(&key) {
                return Err(PySyntaxError::new_err(format!(
                    "keyword: {key:?} cannot be used as argument name in compone, use an underscore at the end instead"
                )));
            }
            if !signature.params.iter().any(|param| param.name == key) {
                return Err(PyTypeError::new_err(format!(
                    "got an unexpected keyword argument '{key}'"
                )));
            }
        }
    }

    Ok(Some((bound_args, bound_kwargs, None)))
}

#[inline]
fn bind_arguments_in_keyword_order(
    py: Python<'_>,
    signature: &SignatureSpec,
    kwargs: &Bound<'_, PyDict>,
) -> Option<InitBoundState> {
    if kwargs.len() != signature.params.len() {
        return None;
    }

    let mut bound_args = Args::new();
    let mut bound_kwargs = Kwargs::with_capacity(
        signature
            .params
            .len()
            .saturating_sub(signature.positional_args.len()),
    );
    for (param, (key, value)) in signature.params.iter().zip(kwargs.iter()) {
        if key.as_ptr() != param.py_name.as_ptr() {
            let key_str = key.cast::<PyString>().ok()?.to_str().ok()?;
            if key_str != param.name {
                return None;
            }
        }
        let val = value.unbind();
        match param.kind {
            ParamKind::PosOrKw => bound_args.push(val),
            ParamKind::KwOnly => bound_kwargs.push((param.py_name.clone_ref(py), val)),
            ParamKind::PosOnly | ParamKind::VarKw => return None,
        }
    }
    Some((bound_args, bound_kwargs, None))
}

fn bind_zero_arguments_without_kwargs(
    py: Python<'_>,
    signature: &SignatureSpec,
) -> PyResult<BoundState> {
    let mut bound_args = Args::new();
    let mut bound_kwargs = Kwargs::new();
    for param in &signature.params {
        match param.kind {
            ParamKind::PosOnly | ParamKind::PosOrKw => {
                let value = param.default.as_ref().ok_or_else(|| {
                    PyTypeError::new_err(format!("missing a required argument: '{}'", param.name))
                })?;
                bound_args.push(value.clone_ref(py));
            }
            ParamKind::KwOnly => {
                let value = param.default.as_ref().ok_or_else(|| {
                    PyTypeError::new_err(format!("missing a required argument: '{}'", param.name))
                })?;
                bound_kwargs.push((param.py_name.clone_ref(py), value.clone_ref(py)));
            }
            ParamKind::VarKw => {}
        }
    }
    Ok((bound_args, bound_kwargs))
}

fn bind_arguments_without_kwargs(
    py: Python<'_>,
    signature: &SignatureSpec,
    args: &Bound<'_, PyTuple>,
) -> PyResult<BoundState> {
    if args.len() > signature.positional_args.len() {
        return Err(PyTypeError::new_err("too many positional arguments"));
    }

    let mut arg_index = 0;
    let mut bound_args = Args::new();
    let mut bound_kwargs = Kwargs::new();
    for param in &signature.params {
        match param.kind {
            ParamKind::PosOnly | ParamKind::PosOrKw => {
                let value = if arg_index < args.len() {
                    let value = args.get_item(arg_index)?.unbind();
                    arg_index += 1;
                    value
                } else if let Some(default) = &param.default {
                    default.clone_ref(py)
                } else {
                    return Err(PyTypeError::new_err(format!(
                        "missing a required argument: '{}'",
                        param.name
                    )));
                };
                bound_args.push(value);
            }
            ParamKind::KwOnly => {
                let value = param.default.as_ref().ok_or_else(|| {
                    PyTypeError::new_err(format!(
                        "missing a required argument: '{}'",
                        param.name
                    ))
                })?;
                bound_kwargs.push((param.py_name.clone_ref(py), value.clone_ref(py)));
            }
            ParamKind::VarKw => {}
        }
    }

    Ok((bound_args, bound_kwargs))
}

fn bind_arguments_rust(
    py: Python<'_>,
    signature: &SignatureSpec,
    args: &Bound<'_, PyTuple>,
    kwargs: &Bound<'_, PyDict>,
) -> PyResult<BoundState> {
    let mut remaining = extract_string_dict_items(py, kwargs)?;
    let mut assigned: Vec<Option<Py<PyAny>>> = signature.params.iter().map(|_| None).collect();

    if args.len() > signature.positional_args.len() {
        return Err(PyTypeError::new_err("too many positional arguments"));
    }

    for (arg_index, value) in args.iter_borrowed().enumerate() {
        assigned[arg_index] = Some(value.to_owned().unbind());
    }

    for (index, param) in signature.params.iter().enumerate() {
        if param.kind == ParamKind::VarKw {
            continue;
        }

        if param.kind != ParamKind::PosOnly {
            let param_ptr = param.py_name.as_ptr();
            if let Some(position) = remaining.iter().position(|(key, _)| {
                if key.as_ptr() == param_ptr {
                    return true;
                }
                key.bind(py).to_str().ok() == Some(param.name.as_str())
            }) {
                if assigned[index].is_some() {
                    return Err(PyTypeError::new_err(format!(
                        "multiple values for argument '{}'",
                        param.name
                    )));
                }
                assigned[index] = Some(remaining.remove(position).1);
            }
        }

        if assigned[index].is_none() {
            if let Some(default) = &param.default {
                assigned[index] = Some(default.clone_ref(py));
            } else {
                return Err(PyTypeError::new_err(format!(
                    "missing a required argument: '{}'",
                    param.name
                )));
            }
        }
    }

    if signature.var_keyword.is_none() && !remaining.is_empty() {
        let key_name = remaining[0].0.bind(py).to_string_lossy();
        return Err(PyTypeError::new_err(format!(
            "got an unexpected keyword argument '{key_name}'"
        )));
    }

    let mut bound_args = Args::new();
    let mut bound_kwargs = Kwargs::new();

    for (index, param) in signature.params.iter().enumerate() {
        match param.kind {
            ParamKind::PosOnly | ParamKind::PosOrKw => {
                let value = assigned[index]
                    .take()
                    .expect("positional argument must be assigned");
                bound_args.push(value);
            }
            ParamKind::KwOnly => {
                let value = assigned[index]
                    .take()
                    .expect("keyword-only argument must be assigned");
                bound_kwargs.push((param.py_name.clone_ref(py), value));
            }
            ParamKind::VarKw => bound_kwargs.extend(remaining.drain(..)),
        }
    }

    Ok((bound_args, bound_kwargs))
}

#[inline]
fn clone_args(py: Python<'_>, values: &[Py<PyAny>]) -> Args {
    values.iter().map(|value| value.clone_ref(py)).collect()
}

#[inline]
fn clone_py_vec(py: Python<'_>, values: &[Py<PyAny>]) -> SmallVec<[Py<PyAny>; 4]> {
    values.iter().map(|value| value.clone_ref(py)).collect()
}

#[inline]
fn clone_kwarg_vec(py: Python<'_>, values: &[(Py<PyString>, Py<PyAny>)]) -> Kwargs {
    values
        .iter()
        .map(|(key, value)| (key.clone_ref(py), value.clone_ref(py)))
        .collect()
}

fn copy_py_vec(
    py: Python<'_>,
    copy_module: &Bound<'_, PyModule>,
    values: &[Py<PyAny>],
) -> PyResult<Vec<Py<PyAny>>> {
    values
        .iter()
        .map(|value| {
            copy_module
                .call_method1("copy", (value.bind(py),))
                .map(Bound::unbind)
        })
        .collect()
}

fn copy_kwarg_vec(
    py: Python<'_>,
    copy_module: &Bound<'_, PyModule>,
    values: &[(Py<PyString>, Py<PyAny>)],
) -> PyResult<Kwargs> {
    values
        .iter()
        .map(|(key, value)| {
            Ok((
                key.clone_ref(py),
                copy_module.call_method1("copy", (value.bind(py),))?.unbind(),
            ))
        })
        .collect()
}

fn dict_from_py_items<'py>(
    py: Python<'py>,
    values: &[(Py<PyString>, Py<PyAny>)],
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (key, value) in values {
        dict.set_item(key.bind(py), value.bind(py))?;
    }
    Ok(dict)
}

fn keyword_check_target_for_cls<'py>(
    cls: &Bound<'py, PyAny>,
    metadata: &ClassMetadata,
) -> PyResult<Bound<'py, PyAny>> {
    match metadata.kind {
        ComponentKind::Func => cls.getattr("_func"),
        ComponentKind::Class => cls.getattr("_render_func"),
        _ => Ok(cls.clone()),
    }
}

#[inline]
fn take_render_buf() -> String {
    RENDER_BUF.with(|slot| match slot.borrow_mut().take() {
        Some(mut buf) => {
            buf.clear();
            buf
        }
        None => String::with_capacity(256),
    })
}

#[inline]
fn restore_render_buf(buf: String) {
    if buf.capacity() <= MAX_RETAINED_RENDER_BUF_CAP {
        RENDER_BUF.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(buf);
            }
        });
    }
}

fn render_instance(slf: &Bound<'_, RustComponent>) -> PyResult<Py<PyAny>> {
    let py = slf.py();
    let type_ptr;
    let kind;
    let empty_element_or_void;
    let mut snapshot_probe = None;
    let mut fast_fp_result = None;

    {
        let borrowed = slf.borrow();
        type_ptr = borrowed.type_ptr;
        kind = borrowed.kind;
        empty_element_or_void = matches!(kind, ComponentKind::Element | ComponentKind::Void)
            && borrowed.kwargs.is_empty()
            && borrowed.children.is_empty();

        if !empty_element_or_void
            && matches!(
                kind,
                ComponentKind::Element | ComponentKind::Void | ComponentKind::Func
            )
        {
            match probe_last_cache_fast(py, type_ptr, &borrowed) {
                LastCacheProbe::Hit(entry) => {
                    return Ok(entry.safe.clone_ref(py));
                }
                LastCacheProbe::SnapshotCheck {
                    key,
                    entry,
                    pairs,
                    reset_misses,
                } => {
                    snapshot_probe = Some((key, entry, pairs, reset_misses));
                }
                LastCacheProbe::Miss => {
                    fast_fp_result =
                        Some(compute_component_fingerprint_fast(py, type_ptr, &borrowed));
                }
            }
        }
    }

    if let Some((key, entry, pairs, reset_misses)) = snapshot_probe {
        let matched = pairs
            .iter()
            .all(|(snap, live)| snap.bind(py).eq(live.bind(py)).unwrap_or(false));
        if matched {
            if reset_misses {
                update_last_cache_misses(type_ptr, &key, false);
            }
            return Ok(entry.safe.clone_ref(py));
        }
        update_last_cache_misses(type_ptr, &key, true);
        let borrowed = slf.borrow();
        fast_fp_result = Some(compute_component_fingerprint_fast(py, type_ptr, &borrowed));
    }

    if empty_element_or_void {
        if let Some(cached) = empty_render_cache_get(py, slf, type_ptr, kind)? {
            return Ok(cached);
        }
    }

    match fast_fp_result {
        Some(Some(Ok(fingerprint))) => {
            if let Some(cached) = render_cache_lookup_fast_safe(py, type_ptr, fingerprint, slf) {
                return Ok(cached);
            }

            let mut buf = take_render_buf();
            if let Err(err) = render_instance_uncached_into(slf, kind, &mut buf) {
                restore_render_buf(buf);
                return Err(err);
            }
            let safe_rendered = match safe_from_str(py, &buf) {
                Ok(safe) => safe,
                Err(err) => {
                    restore_render_buf(buf);
                    return Err(err);
                }
            };
            if render_cache_should_store(fingerprint) {
                if let Some(key) = render_cache_key(slf)? {
                    let rendered = buf.clone();
                    restore_render_buf(buf);
                    render_cache_set(py, key, rendered, &safe_rendered);
                } else {
                    restore_render_buf(buf);
                }
            } else {
                restore_render_buf(buf);
            }
            return Ok(safe_rendered);
        }
        Some(Some(Err(()))) => {
            if let Some(cached) = render_last_cache_slow_safe(py, type_ptr, slf)? {
                return Ok(cached);
            }
            if let Some(key) = render_cache_key(slf)? {
                if let Some(cached) = render_cache_lookup_slow_safe(py, &key)? {
                    return Ok(cached);
                }
                let mut buf = take_render_buf();
                if let Err(err) = render_instance_uncached_into(slf, kind, &mut buf) {
                    restore_render_buf(buf);
                    return Err(err);
                }
                let safe_rendered = match safe_from_str(py, &buf) {
                    Ok(safe) => safe,
                    Err(err) => {
                        restore_render_buf(buf);
                        return Err(err);
                    }
                };
                if render_cache_should_store(key.fingerprint) {
                    let rendered = buf.clone();
                    restore_render_buf(buf);
                    render_cache_set(py, key, rendered, &safe_rendered);
                } else {
                    restore_render_buf(buf);
                }
                return Ok(safe_rendered);
            }
        }
        Some(None) | None => {}
    }

    let mut buf = take_render_buf();
    if let Err(err) = render_instance_uncached_into(slf, kind, &mut buf) {
        restore_render_buf(buf);
        return Err(err);
    }
    let safe_rendered = safe_from_str(py, &buf);
    restore_render_buf(buf);
    safe_rendered
}

fn empty_render_cache_get(
    py: Python<'_>,
    slf: &Bound<'_, RustComponent>,
    type_ptr: usize,
    kind: ComponentKind,
) -> PyResult<Option<Py<PyAny>>> {
    if let Some(cached) = EMPTY_RENDER_CACHE.with(|cache| {
        let cache = cache.borrow();
        let cached = cache[empty_render_cache_slot(type_ptr)].as_ref()?;
        (cached.type_ptr == type_ptr).then(|| cached.safe.clone_ref(py))
    }) {
        return Ok(Some(cached));
    }

    let mut buf = take_render_buf();
    if let Err(err) = render_instance_uncached_into(slf, kind, &mut buf) {
        restore_render_buf(buf);
        return Err(err);
    }
    let safe = match safe_from_str(py, &buf) {
        Ok(safe) => safe,
        Err(err) => {
            restore_render_buf(buf);
            return Err(err);
        }
    };
    restore_render_buf(buf);
    EMPTY_RENDER_CACHE.with(|cache| {
        cache.borrow_mut()[empty_render_cache_slot(type_ptr)] = Some(EmptyRenderedCacheEntry {
            type_ptr,
            safe: safe.clone_ref(py),
        });
    });
    Ok(Some(safe))
}

#[inline]
fn empty_render_cache_slot(type_ptr: usize) -> usize {
    (type_ptr >> 4) & (EMPTY_RENDER_CACHE_SLOTS - 1)
}

fn render_instance_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    let type_ptr;
    let kind;
    let mut snapshot_probe = None;
    let mut fast_fp_result = None;

    {
        let borrowed = slf.borrow();
        type_ptr = borrowed.type_ptr;
        kind = borrowed.kind;
        if kind == ComponentKind::Func {
            match probe_last_cache_fast(py, type_ptr, &borrowed) {
                LastCacheProbe::Hit(entry) => {
                    out.push_str(&entry.rendered);
                    return Ok(());
                }
                LastCacheProbe::SnapshotCheck {
                    key,
                    entry,
                    pairs,
                    reset_misses,
                } => {
                    snapshot_probe = Some((key, entry, pairs, reset_misses));
                }
                LastCacheProbe::Miss => {
                    fast_fp_result =
                        Some(compute_component_fingerprint_fast(py, type_ptr, &borrowed));
                }
            }
        }
    }

    if let Some((key, entry, pairs, reset_misses)) = snapshot_probe {
        let matched = pairs
            .iter()
            .all(|(snap, live)| snap.bind(py).eq(live.bind(py)).unwrap_or(false));
        if matched {
            if reset_misses {
                update_last_cache_misses(type_ptr, &key, false);
            }
            out.push_str(&entry.rendered);
            return Ok(());
        }
        update_last_cache_misses(type_ptr, &key, true);
        let borrowed = slf.borrow();
        fast_fp_result = Some(compute_component_fingerprint_fast(py, type_ptr, &borrowed));
    }

    match fast_fp_result {
        Some(Some(Ok(fingerprint))) => {
            if render_cache_lookup_fast_into(py, type_ptr, fingerprint, slf, out) {
                return Ok(());
            }
            let start = out.len();
            render_instance_uncached_into(slf, kind, out)?;
            if render_cache_should_store(fingerprint) {
                if let Some(key) = render_cache_key(slf)? {
                    let rendered = out[start..].to_owned();
                    let safe_rendered = safe_from_str(py, &rendered)?;
                    render_cache_set(py, key, rendered, &safe_rendered);
                }
            }
            return Ok(());
        }
        Some(Some(Err(()))) => {
            if render_last_cache_slow_into(py, type_ptr, slf, out)? {
                return Ok(());
            }
            if let Some(key) = render_cache_key(slf)? {
                if render_cache_lookup_slow_into(py, &key, out)? {
                    return Ok(());
                }
                let start = out.len();
                render_instance_uncached_into(slf, kind, out)?;
                if render_cache_should_store(key.fingerprint) {
                    let rendered = out[start..].to_owned();
                    let safe_rendered = safe_from_str(py, &rendered)?;
                    render_cache_set(py, key, rendered, &safe_rendered);
                }
                return Ok(());
            }
        }
        Some(None) | None => {}
    }

    render_instance_uncached_into(slf, kind, out)
}

#[inline]
fn render_instance_uncached_into(
    slf: &Bound<'_, RustComponent>,
    kind: ComponentKind,
    out: &mut String,
) -> PyResult<()> {
    match kind {
        ComponentKind::Void => render_void_into(slf, out),
        ComponentKind::Element => render_element_into(slf, out),
        ComponentKind::Func => render_func_component_into(slf, out),
        ComponentKind::Class => render_class_component_into(slf, out),
        ComponentKind::Comment => render_comment_into(slf, out),
        ComponentKind::Unknown => Ok(()),
    }
}

#[inline]
fn bloom_contains(fingerprint: u64) -> bool {
    let word = ((fingerprint >> 6) as usize) & (RENDER_CACHE_BLOOM_WORDS - 1);
    let bit = 1_u64 << (fingerprint & 63);
    RENDER_CACHE_BLOOM.with(|bloom| (bloom.borrow()[word] & bit) != 0)
}

#[inline]
fn bloom_insert(fingerprint: u64) {
    let word = ((fingerprint >> 6) as usize) & (RENDER_CACHE_BLOOM_WORDS - 1);
    let bit = 1_u64 << (fingerprint & 63);
    RENDER_CACHE_BLOOM.with(|bloom| {
        bloom.borrow_mut()[word] |= bit;
    });
}

enum LastCacheProbe {
    Hit(Rc<RenderedCacheEntry>),
    SnapshotCheck {
        key: Rc<FlatRenderCacheKey>,
        entry: Rc<RenderedCacheEntry>,
        pairs: SmallVec<[(Py<PyAny>, Py<PyAny>); 4]>,
        reset_misses: bool,
    },
    Miss,
}

#[inline]
fn probe_last_cache_fast(
    py: Python<'_>,
    type_ptr: usize,
    borrowed: &RustComponent,
) -> LastCacheProbe {
    LAST_RENDER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let Some(cached) = cache[last_render_cache_slot(type_ptr)].as_mut() else {
            return LastCacheProbe::Miss;
        };
        if cached.type_ptr != type_ptr || cached.misses >= 2 || cached.key.has_slow {
            return LastCacheProbe::Miss;
        }
        match &cached.key.fast_match {
            FastKeyMatch::PureIdentity { args, children } => {
                if borrowed.kwargs.is_empty()
                    && borrowed.args.len() == args.len()
                    && borrowed.children.len() == children.len()
                    && borrowed
                        .args
                        .iter()
                        .zip(args.iter())
                        .all(|(a, &p)| a.as_ptr() as usize == p)
                    && borrowed
                        .children
                        .as_slice()
                        .iter()
                        .zip(children.iter())
                        .all(|(c, &p)| c.as_ptr() as usize == p)
                {
                    if cached.misses != 0 {
                        cached.misses = 0;
                    }
                    LastCacheProbe::Hit(cached.entry.clone())
                } else {
                    cached.misses = cached.misses.saturating_add(1);
                    LastCacheProbe::Miss
                }
            }
            FastKeyMatch::SnapshotArgs { args, children } => {
                if !borrowed.kwargs.is_empty()
                    || borrowed.args.len() != args.len()
                    || borrowed.children.len() != children.len()
                    || !borrowed
                        .children
                        .as_slice()
                        .iter()
                        .zip(children.iter())
                        .all(|(c, &p)| c.as_ptr() as usize == p)
                {
                    cached.misses = cached.misses.saturating_add(1);
                    return LastCacheProbe::Miss;
                }
                let mut pairs: SmallVec<[(Py<PyAny>, Py<PyAny>); 4]> = SmallVec::new();
                for (live, matcher) in borrowed.args.iter().zip(args.iter()) {
                    match matcher {
                        FastArgMatcher::Identity(ptr) => {
                            if live.as_ptr() as usize != *ptr {
                                cached.misses = cached.misses.saturating_add(1);
                                return LastCacheProbe::Miss;
                            }
                        }
                        FastArgMatcher::SnapshotEq(snap) => {
                            pairs.push((snap.clone_ref(py), live.clone_ref(py)));
                        }
                    }
                }
                LastCacheProbe::SnapshotCheck {
                    key: cached.key.clone(),
                    entry: cached.entry.clone(),
                    pairs,
                    reset_misses: cached.misses != 0,
                }
            }
            FastKeyMatch::General => {
                if component_matches_flat_key_fast(py, type_ptr, borrowed, &cached.key) {
                    if cached.misses != 0 {
                        cached.misses = 0;
                    }
                    LastCacheProbe::Hit(cached.entry.clone())
                } else {
                    cached.misses = cached.misses.saturating_add(1);
                    LastCacheProbe::Miss
                }
            }
        }
    })
}

#[inline]
fn update_last_cache_misses(type_ptr: usize, key: &Rc<FlatRenderCacheKey>, increment: bool) {
    LAST_RENDER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(cached) = cache[last_render_cache_slot(type_ptr)].as_mut() {
            if cached.type_ptr == type_ptr && Rc::ptr_eq(&cached.key, key) {
                cached.misses = if increment {
                    cached.misses.saturating_add(1)
                } else {
                    0
                };
            }
        }
    });
}

fn render_last_cache_slow_safe(
    py: Python<'_>,
    type_ptr: usize,
    slf: &Bound<'_, RustComponent>,
) -> PyResult<Option<Py<PyAny>>> {
    Ok(render_last_cache_slow_entry(py, type_ptr, slf)?.map(|entry| entry.safe.clone_ref(py)))
}

fn render_last_cache_slow_into(
    py: Python<'_>,
    type_ptr: usize,
    slf: &Bound<'_, RustComponent>,
    out: &mut String,
) -> PyResult<bool> {
    if let Some(entry) = render_last_cache_slow_entry(py, type_ptr, slf)? {
        out.push_str(&entry.rendered);
        Ok(true)
    } else {
        Ok(false)
    }
}

fn render_last_cache_slow_entry(
    py: Python<'_>,
    type_ptr: usize,
    slf: &Bound<'_, RustComponent>,
) -> PyResult<Option<Rc<RenderedCacheEntry>>> {
    let cached = LAST_RENDER_CACHE.with(|cache| {
        let cache = cache.borrow();
        let cached = cache[last_render_cache_slot(type_ptr)].as_ref()?;
        if cached.type_ptr != type_ptr || cached.misses >= 2 {
            return None;
        }
        Some((cached.key.clone(), cached.entry.clone()))
    });
    let Some((key, entry)) = cached else {
        return Ok(None);
    };
    let matches = component_matches_flat_key_slow(py, slf, &key)?;
    LAST_RENDER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let Some(cached) = cache[last_render_cache_slot(type_ptr)].as_mut() else {
            return;
        };
        if cached.type_ptr == type_ptr && Rc::ptr_eq(&cached.key, &key) {
            cached.misses = if matches {
                0
            } else {
                cached.misses.saturating_add(1)
            };
        }
    });
    if matches {
        Ok(Some(entry))
    } else {
        Ok(None)
    }
}

fn render_cache_lookup_fast_safe(
    py: Python<'_>,
    type_ptr: usize,
    fingerprint: u64,
    slf: &Bound<'_, RustComponent>,
) -> Option<Py<PyAny>> {
    if !bloom_contains(fingerprint) {
        return None;
    }
    let borrowed = slf.borrow();
    let matched = RENDER_CACHE.with(|cache| {
        let cache = cache.borrow();
        let bucket = cache.get(&fingerprint)?;
        for (key, entry) in bucket {
            if !key.has_slow && component_matches_flat_key_fast(py, type_ptr, &borrowed, key) {
                return Some((key.clone(), entry.clone()));
            }
        }
        None
    })?;
    drop(borrowed);
    set_last_render_cache_entry(type_ptr, matched.0, matched.1.clone(), false);
    Some(matched.1.safe.clone_ref(py))
}

fn render_cache_lookup_fast_into(
    py: Python<'_>,
    type_ptr: usize,
    fingerprint: u64,
    slf: &Bound<'_, RustComponent>,
    out: &mut String,
) -> bool {
    if !bloom_contains(fingerprint) {
        return false;
    }
    let borrowed = slf.borrow();
    let matched = RENDER_CACHE.with(|cache| {
        let cache = cache.borrow();
        let bucket = cache.get(&fingerprint)?;
        for (key, entry) in bucket {
            if !key.has_slow && component_matches_flat_key_fast(py, type_ptr, &borrowed, key) {
                return Some((key.clone(), entry.clone()));
            }
        }
        None
    });
    drop(borrowed);
    if let Some((key, entry)) = matched {
        out.push_str(&entry.rendered);
        set_last_render_cache_entry(type_ptr, key, entry, false);
        true
    } else {
        false
    }
}

fn render_cache_lookup_slow_safe(
    py: Python<'_>,
    key: &FlatRenderCacheKey,
) -> PyResult<Option<Py<PyAny>>> {
    Ok(render_cache_lookup_slow_entry(py, key)?.map(|entry| entry.safe.clone_ref(py)))
}

fn render_cache_lookup_slow_into(
    py: Python<'_>,
    key: &FlatRenderCacheKey,
    out: &mut String,
) -> PyResult<bool> {
    if let Some(entry) = render_cache_lookup_slow_entry(py, key)? {
        out.push_str(&entry.rendered);
        Ok(true)
    } else {
        Ok(false)
    }
}

fn render_cache_lookup_slow_entry(
    _py: Python<'_>,
    key: &FlatRenderCacheKey,
) -> PyResult<Option<Rc<RenderedCacheEntry>>> {
    if !bloom_contains(key.fingerprint) {
        return Ok(None);
    }
    let matched = RENDER_CACHE.with(|cache| {
        let cache = cache.borrow();
        let bucket = cache.get(&key.fingerprint)?;
        for (stored_key, entry) in bucket {
            if stored_key.as_ref() == key {
                return Some((stored_key.clone(), entry.clone()));
            }
        }
        None
    });
    if let Some((stored_key, entry)) = matched {
        set_last_render_cache_entry(key.type_ptr, stored_key, entry.clone(), false);
        Ok(Some(entry))
    } else {
        Ok(None)
    }
}

#[inline]
fn render_cache_should_store(fingerprint: u64) -> bool {
    let w1 = ((fingerprint >> 6) as usize) & (RENDER_CACHE_BLOOM_WORDS - 1);
    let b1 = 1_u64 << (fingerprint & 63);
    let w2 = ((fingerprint >> 18) as usize) & (RENDER_CACHE_BLOOM_WORDS - 1);
    let b2 = 1_u64 << ((fingerprint >> 12) & 63);
    RENDER_CACHE_ADMISSION_BLOOM.with(|bloom| {
        let mut bloom = bloom.borrow_mut();
        if (bloom[w1] & b1) != 0 && (bloom[w2] & b2) != 0 {
            return true;
        }
        bloom[w1] |= b1;
        bloom[w2] |= b2;
        false
    })
}

fn render_cache_set(py: Python<'_>, key: FlatRenderCacheKey, rendered: String, safe: &Py<PyAny>) {
    let type_ptr = key.type_ptr;
    let fingerprint = key.fingerprint;
    let key = Rc::new(key);
    let entry = Rc::new(RenderedCacheEntry {
        rendered,
        safe: safe.clone_ref(py),
    });
    let cleared = RENDER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let count = RENDER_CACHE_COUNT.with(|c| c.get());
        let cleared = count >= MAX_RENDER_CACHE_ENTRIES;
        if cleared {
            cache.clear();
            RENDER_CACHE_COUNT.with(|c| c.set(0));
            RENDER_CACHE_BLOOM.with(|bloom| bloom.borrow_mut().fill(0));
            RENDER_CACHE_ADMISSION_BLOOM.with(|bloom| bloom.borrow_mut().fill(0));
        }
        let bucket = cache.entry(fingerprint).or_default();
        if let Some(existing) = bucket.iter_mut().find(|(k, _)| k.as_ref() == key.as_ref()) {
            *existing = (key.clone(), entry.clone());
        } else {
            bucket.push((key.clone(), entry.clone()));
            RENDER_CACHE_COUNT.with(|c| c.set(c.get() + 1));
        }
        cleared
    });
    bloom_insert(fingerprint);
    set_last_render_cache_entry(type_ptr, key, entry, cleared);
}

fn set_last_render_cache_entry(
    type_ptr: usize,
    key: Rc<FlatRenderCacheKey>,
    entry: Rc<RenderedCacheEntry>,
    cleared: bool,
) {
    LAST_RENDER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cleared {
            for entry in cache.iter_mut() {
                *entry = None;
            }
        }
        cache[last_render_cache_slot(type_ptr)] = Some(LastRenderedCacheEntry {
            type_ptr,
            key,
            entry,
            misses: 0,
        });
    });
}

#[inline]
fn last_render_cache_slot(type_ptr: usize) -> usize {
    (type_ptr >> 4) & (LAST_RENDER_CACHE_SLOTS - 1)
}

#[inline]
fn component_matches_flat_key_fast(
    py: Python<'_>,
    type_ptr: usize,
    borrowed: &RustComponent,
    key: &FlatRenderCacheKey,
) -> bool {
    if type_ptr != key.type_ptr
        || borrowed.args.len() != key.nargs as usize
        || borrowed.kwargs.len() != key.nkwargs as usize
        || borrowed.children.len() != key.nchildren as usize
    {
        return false;
    }

    if let FastKeyMatch::PureIdentity { args, children } = &key.fast_match {
        return borrowed.kwargs.is_empty()
            && borrowed
                .args
                .iter()
                .zip(args.iter())
                .all(|(a, &p)| a.as_ptr() as usize == p)
            && borrowed
                .children
                .as_slice()
                .iter()
                .zip(children.iter())
                .all(|(c, &p)| c.as_ptr() as usize == p);
    }

    let mut cursor = 0_usize;
    let ops = &key.ops;
    let ptr_pool = &key.ptr_pool;
    let kw_names = &key.kw_names;
    for arg in &borrowed.args {
        if !match_flat_op_fast(
            py,
            arg.bind(py),
            ops,
            ptr_pool,
            kw_names,
            &mut cursor,
            MAX_RENDER_CACHE_KEY_DEPTH,
        ) {
            return false;
        }
    }
    for (name, value) in borrowed.kwargs.as_slice() {
        let Some(&FlatKeyOp::KwName(kw_idx)) = ops.get(cursor) else {
            return false;
        };
        cursor += 1;
        let cached_kw = &kw_names[kw_idx as usize];
        if name.as_ptr() != cached_kw.as_ptr()
            && name.bind(py).to_str().ok() != cached_kw.bind(py).to_str().ok()
        {
            return false;
        }
        if !match_flat_op_fast(
            py,
            value.bind(py),
            ops,
            ptr_pool,
            kw_names,
            &mut cursor,
            MAX_RENDER_CACHE_KEY_DEPTH,
        ) {
            return false;
        }
    }
    for child in borrowed.children.as_slice() {
        if !match_flat_op_fast(
            py,
            child.bind(py),
            ops,
            ptr_pool,
            kw_names,
            &mut cursor,
            MAX_RENDER_CACHE_KEY_DEPTH,
        ) {
            return false;
        }
    }
    true
}

#[inline]
fn match_flat_op_fast(
    py: Python<'_>,
    val: &Bound<'_, PyAny>,
    ops: &[FlatKeyOp],
    ptr_pool: &[usize],
    kw_names: &[Py<PyString>],
    cursor: &mut usize,
    depth: usize,
) -> bool {
    if depth == 0 {
        return false;
    }
    let Some(op) = ops.get(*cursor) else {
        return false;
    };
    *cursor += 1;
    let ptr = val.as_ptr() as usize;
    match op {
        FlatKeyOp::Identity(cached_ptr) => ptr == *cached_ptr,
        FlatKeyOp::None => NONE_PTR
            .get(py)
            .map_or_else(|| val.is_none(), |&p| ptr == p),
        FlatKeyOp::Bool(cached_bool) => {
            if *cached_bool {
                TRUE_PTR
                    .get(py)
                    .map_or_else(|| val.is_exact_instance_of::<PyBool>() && val.extract::<bool>().unwrap_or(false), |&p| ptr == p)
            } else {
                FALSE_PTR
                    .get(py)
                    .map_or_else(|| val.is_exact_instance_of::<PyBool>() && !val.extract::<bool>().unwrap_or(true), |&p| ptr == p)
            }
        }
        FlatKeyOp::ListOfIdentities { start, len } => {
            let Ok(list) = val.cast_exact::<PyList>() else {
                return false;
            };
            let n = *len as usize;
            if list.len() != n {
                return false;
            }
            let expected = &ptr_pool[*start as usize..*start as usize + n];
            list.iter()
                .zip(expected.iter())
                .all(|(item, &p)| item.as_ptr() as usize == p)
        }
        FlatKeyOp::TupleOfIdentities { start, len } => {
            let Ok(tuple) = val.cast_exact::<PyTuple>() else {
                return false;
            };
            let n = *len as usize;
            if tuple.len() != n {
                return false;
            }
            let expected = &ptr_pool[*start as usize..*start as usize + n];
            tuple
                .iter_borrowed()
                .zip(expected.iter())
                .all(|(item, &p)| item.as_ptr() as usize == p)
        }
        FlatKeyOp::DictOfIdentities { start, len } => {
            let Ok(dict) = val.cast_exact::<PyDict>() else {
                return false;
            };
            let n = *len as usize;
            if dict.len() != n {
                return false;
            }
            let expected = &ptr_pool[*start as usize..*start as usize + n * 2];
            let mut idx = 0;
            for (k, v) in dict.iter() {
                if k.as_ptr() as usize != expected[idx]
                    || v.as_ptr() as usize != expected[idx + 1]
                {
                    return false;
                }
                idx += 2;
            }
            true
        }
        FlatKeyOp::List(len) => {
            let Ok(list) = val.cast_exact::<PyList>() else {
                return false;
            };
            if list.len() != *len as usize {
                return false;
            }
            for item in list.iter() {
                if let Some(&FlatKeyOp::Identity(cached_ptr)) = ops.get(*cursor) {
                    *cursor += 1;
                    if item.as_ptr() as usize != cached_ptr {
                        return false;
                    }
                    continue;
                }
                if !match_flat_op_fast(py, &item, ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
            }
            true
        }
        FlatKeyOp::Tuple(len) => {
            let Ok(tuple) = val.cast_exact::<PyTuple>() else {
                return false;
            };
            if tuple.len() != *len as usize {
                return false;
            }
            for item in tuple.iter_borrowed() {
                if let Some(&FlatKeyOp::Identity(cached_ptr)) = ops.get(*cursor) {
                    *cursor += 1;
                    if item.as_ptr() as usize != cached_ptr {
                        return false;
                    }
                    continue;
                }
                if !match_flat_op_fast(py, &item, ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
            }
            true
        }
        FlatKeyOp::Dict(len) => {
            let Ok(dict) = val.cast_exact::<PyDict>() else {
                return false;
            };
            if dict.len() != *len as usize {
                return false;
            }
            for (k, v) in dict.iter() {
                if let Some(&FlatKeyOp::Identity(cached_k)) = ops.get(*cursor) {
                    *cursor += 1;
                    if k.as_ptr() as usize != cached_k {
                        return false;
                    }
                } else if !match_flat_op_fast(py, &k, ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
                if let Some(&FlatKeyOp::Identity(cached_v)) = ops.get(*cursor) {
                    *cursor += 1;
                    if v.as_ptr() as usize != cached_v {
                        return false;
                    }
                } else if !match_flat_op_fast(py, &v, ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
            }
            true
        }
        FlatKeyOp::Component {
            type_ptr,
            nargs,
            nkwargs,
            nchildren,
        } => {
            let Ok(comp) = val.cast::<RustComponent>() else {
                return false;
            };
            let Ok(comp_ref) = comp.try_borrow() else {
                return false;
            };
            if comp_ref.type_ptr != *type_ptr
                || comp_ref.args.len() != *nargs as usize
                || comp_ref.kwargs.len() != *nkwargs as usize
                || comp_ref.children.len() != *nchildren as usize
            {
                return false;
            }
            for arg in &comp_ref.args {
                if !match_flat_op_fast(py, arg.bind(py), ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
            }
            for (name, value) in comp_ref.kwargs.as_slice() {
                let Some(&FlatKeyOp::KwName(kw_idx)) = ops.get(*cursor) else {
                    return false;
                };
                *cursor += 1;
                let cached_kw = &kw_names[kw_idx as usize];
                if name.as_ptr() != cached_kw.as_ptr()
                    && name.bind(py).to_str().ok() != cached_kw.bind(py).to_str().ok()
                {
                    return false;
                }
                if !match_flat_op_fast(py, value.bind(py), ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
            }
            for child in comp_ref.children.as_slice() {
                if !match_flat_op_fast(py, child.bind(py), ops, ptr_pool, kw_names, cursor, depth - 1) {
                    return false;
                }
            }
            true
        }
        FlatKeyOp::KwName(_) | FlatKeyOp::Slow(_) => false,
    }
}

fn component_matches_flat_key_slow(
    py: Python<'_>,
    slf: &Bound<'_, RustComponent>,
    key: &FlatRenderCacheKey,
) -> PyResult<bool> {
    let (args, kwargs, children) = {
        let borrowed = slf.borrow();
        if borrowed.type_ptr != key.type_ptr
            || borrowed.args.len() != key.nargs as usize
            || borrowed.kwargs.len() != key.nkwargs as usize
            || borrowed.children.len() != key.nchildren as usize
        {
            return Ok(false);
        }
        (
            clone_args(py, &borrowed.args),
            clone_kwarg_vec(py, borrowed.kwargs.as_slice()),
            clone_py_vec(py, borrowed.children.as_slice()),
        )
    };
    let mut cursor = 0_usize;
    let ops = &key.ops;
    let ptr_pool = &key.ptr_pool;
    let kw_names = &key.kw_names;
    let slow = &key.slow_values;
    for arg in &args {
        if !match_flat_op_slow(
            py,
            arg.bind(py),
            ops,
            ptr_pool,
            kw_names,
            slow,
            &mut cursor,
            MAX_RENDER_CACHE_KEY_DEPTH,
        )? {
            return Ok(false);
        }
    }
    for (name, value) in &kwargs {
        let Some(&FlatKeyOp::KwName(kw_idx)) = ops.get(cursor) else {
            return Ok(false);
        };
        cursor += 1;
        let cached_kw = &kw_names[kw_idx as usize];
        if name.as_ptr() != cached_kw.as_ptr()
            && name.bind(py).to_str().ok() != cached_kw.bind(py).to_str().ok()
        {
            return Ok(false);
        }
        if !match_flat_op_slow(
            py,
            value.bind(py),
            ops,
            ptr_pool,
            kw_names,
            slow,
            &mut cursor,
            MAX_RENDER_CACHE_KEY_DEPTH,
        )? {
            return Ok(false);
        }
    }
    for child in &children {
        if !match_flat_op_slow(
            py,
            child.bind(py),
            ops,
            ptr_pool,
            kw_names,
            slow,
            &mut cursor,
            MAX_RENDER_CACHE_KEY_DEPTH,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn match_flat_op_slow(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
    ops: &[FlatKeyOp],
    ptr_pool: &[usize],
    kw_names: &[Py<PyString>],
    slow: &[SlowCacheValue],
    cursor: &mut usize,
    depth: usize,
) -> PyResult<bool> {
    if depth == 0 {
        return Ok(false);
    }
    let Some(op) = ops.get(*cursor) else {
        return Ok(false);
    };
    *cursor += 1;
    let ptr = value.as_ptr() as usize;
    match op {
        FlatKeyOp::Identity(cached_ptr) => Ok(ptr == *cached_ptr),
        FlatKeyOp::None => Ok(value.is_none()),
        FlatKeyOp::Bool(cached_bool) => match value.cast::<PyBool>() {
            Ok(b) => Ok(b.extract::<bool>()? == *cached_bool),
            Err(_) => Ok(false),
        },
        FlatKeyOp::Slow(idx) => match &slow[*idx as usize] {
            SlowCacheValue::Str(cached_s) | SlowCacheValue::SafeStr(cached_s) => {
                let Ok(val_str) = value.cast::<PyString>() else {
                    return Ok(false);
                };
                let safe = is_safe_or_markup_value(py, value)?;
                let expected_safe = matches!(&slow[*idx as usize], SlowCacheValue::SafeStr(_));
                Ok(safe == expected_safe && val_str.to_string_lossy() == cached_s.as_str())
            }
            SlowCacheValue::Int64(cached_i) => match value.cast::<PyInt>() {
                Ok(val_int) => Ok(val_int.extract::<i64>().ok() == Some(*cached_i)),
                Err(_) => Ok(false),
            },
            SlowCacheValue::Int(cached_i) => match value.cast::<PyInt>() {
                Ok(val_int) => Ok(val_int.str()?.to_string_lossy() == cached_i.as_str()),
                Err(_) => Ok(false),
            },
            SlowCacheValue::Float(cached_f) => {
                if value.cast::<PyFloat>().is_err() {
                    return Ok(false);
                }
                Ok(value.repr()?.to_string_lossy() == cached_f.as_str())
            }
        },
        FlatKeyOp::ListOfIdentities { start, len } => {
            let Ok(list) = value.cast_exact::<PyList>() else {
                return Ok(false);
            };
            let n = *len as usize;
            if list.len() != n {
                return Ok(false);
            }
            let expected = &ptr_pool[*start as usize..*start as usize + n];
            Ok(list
                .iter()
                .zip(expected.iter())
                .all(|(item, &p)| item.as_ptr() as usize == p))
        }
        FlatKeyOp::TupleOfIdentities { start, len } => {
            let Ok(tuple) = value.cast_exact::<PyTuple>() else {
                return Ok(false);
            };
            let n = *len as usize;
            if tuple.len() != n {
                return Ok(false);
            }
            let expected = &ptr_pool[*start as usize..*start as usize + n];
            Ok(tuple
                .iter_borrowed()
                .zip(expected.iter())
                .all(|(item, &p)| item.as_ptr() as usize == p))
        }
        FlatKeyOp::DictOfIdentities { start, len } => {
            let Ok(dict) = value.cast_exact::<PyDict>() else {
                return Ok(false);
            };
            let n = *len as usize;
            if dict.len() != n {
                return Ok(false);
            }
            let expected = &ptr_pool[*start as usize..*start as usize + n * 2];
            let mut idx = 0;
            for (k, v) in dict.iter() {
                if k.as_ptr() as usize != expected[idx]
                    || v.as_ptr() as usize != expected[idx + 1]
                {
                    return Ok(false);
                }
                idx += 2;
            }
            Ok(true)
        }
        FlatKeyOp::List(len) => {
            let Ok(list) = value.cast::<PyList>() else {
                return Ok(false);
            };
            if list.len() != *len as usize {
                return Ok(false);
            }
            for item in list.iter() {
                if !match_flat_op_slow(py, &item, ops, ptr_pool, kw_names, slow, cursor, depth - 1)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FlatKeyOp::Tuple(len) => {
            let Ok(tuple) = value.cast::<PyTuple>() else {
                return Ok(false);
            };
            if tuple.len() != *len as usize {
                return Ok(false);
            }
            for item in tuple.iter_borrowed() {
                if !match_flat_op_slow(py, &item, ops, ptr_pool, kw_names, slow, cursor, depth - 1)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FlatKeyOp::Dict(len) => {
            let Ok(dict) = value.cast::<PyDict>() else {
                return Ok(false);
            };
            if dict.len() != *len as usize {
                return Ok(false);
            }
            for (k, v) in dict.iter() {
                if !match_flat_op_slow(py, &k, ops, ptr_pool, kw_names, slow, cursor, depth - 1)?
                    || !match_flat_op_slow(py, &v, ops, ptr_pool, kw_names, slow, cursor, depth - 1)?
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FlatKeyOp::Component {
            type_ptr,
            nargs,
            nkwargs,
            nchildren,
        } => {
            let Ok(comp) = value.cast::<RustComponent>() else {
                return Ok(false);
            };
            let (args, kwargs, children) = {
                let borrowed = comp.borrow();
                if borrowed.type_ptr != *type_ptr
                    || borrowed.args.len() != *nargs as usize
                    || borrowed.kwargs.len() != *nkwargs as usize
                    || borrowed.children.len() != *nchildren as usize
                {
                    return Ok(false);
                }
                (
                    clone_args(py, &borrowed.args),
                    clone_kwarg_vec(py, borrowed.kwargs.as_slice()),
                    clone_py_vec(py, borrowed.children.as_slice()),
                )
            };
            for arg in &args {
                if !match_flat_op_slow(
                    py,
                    arg.bind(py),
                    ops,
                    ptr_pool,
                    kw_names,
                    slow,
                    cursor,
                    depth - 1,
                )? {
                    return Ok(false);
                }
            }
            for (name, v) in &kwargs {
                let Some(&FlatKeyOp::KwName(kw_idx)) = ops.get(*cursor) else {
                    return Ok(false);
                };
                *cursor += 1;
                let cached_kw = &kw_names[kw_idx as usize];
                if name.as_ptr() != cached_kw.as_ptr()
                    && name.bind(py).to_str().ok() != cached_kw.bind(py).to_str().ok()
                {
                    return Ok(false);
                }
                if !match_flat_op_slow(
                    py,
                    v.bind(py),
                    ops,
                    ptr_pool,
                    kw_names,
                    slow,
                    cursor,
                    depth - 1,
                )? {
                    return Ok(false);
                }
            }
            for child in &children {
                if !match_flat_op_slow(
                    py,
                    child.bind(py),
                    ops,
                    ptr_pool,
                    kw_names,
                    slow,
                    cursor,
                    depth - 1,
                )? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FlatKeyOp::KwName(_) => Ok(false),
    }
}

#[inline]
fn compute_component_fingerprint_fast(
    py: Python<'_>,
    type_ptr: usize,
    borrowed: &RustComponent,
) -> Option<Result<u64, ()>> {
    let mut hasher = CacheKeyHasher::default();
    let mut remaining = MAX_RENDER_CACHE_KEY_VALUES;
    match hash_component_fast(
        py,
        type_ptr,
        borrowed,
        &mut hasher,
        &mut remaining,
        MAX_RENDER_CACHE_KEY_DEPTH,
    ) {
        Some(Ok(())) => Some(Ok(hasher.finish())),
        Some(Err(())) => Some(Err(())),
        None => None,
    }
}

#[inline]
fn hash_component_fast(
    py: Python<'_>,
    type_ptr: usize,
    borrowed: &RustComponent,
    hasher: &mut CacheKeyHasher,
    remaining: &mut usize,
    depth: usize,
) -> Option<Result<(), ()>> {
    type_ptr.hash(hasher);
    borrowed.args.len().hash(hasher);
    for arg in &borrowed.args {
        match hash_value_fast(py, arg.bind(py), hasher, remaining, depth) {
            Some(Ok(())) => {}
            other => return other,
        }
    }
    borrowed.kwargs.len().hash(hasher);
    for (name, val) in borrowed.kwargs.as_slice() {
        let Ok(name_str) = name.bind(py).to_str() else {
            return Some(Err(()));
        };
        name_str.hash(hasher);
        match hash_value_fast(py, val.bind(py), hasher, remaining, depth) {
            Some(Ok(())) => {}
            other => return other,
        }
    }
    borrowed.children.len().hash(hasher);
    for child in borrowed.children.as_slice() {
        match hash_value_fast(py, child.bind(py), hasher, remaining, depth) {
            Some(Ok(())) => {}
            other => return other,
        }
    }
    Some(Ok(()))
}

#[inline]
fn hash_value_fast(
    py: Python<'_>,
    val: &Bound<'_, PyAny>,
    hasher: &mut CacheKeyHasher,
    remaining: &mut usize,
    depth: usize,
) -> Option<Result<(), ()>> {
    if depth == 0 || *remaining == 0 {
        return None;
    }
    *remaining -= 1;

    let ptr = val.as_ptr() as usize;
    if NONE_PTR.get(py).map_or_else(|| val.is_none(), |&p| ptr == p) {
        0_u8.hash(hasher);
        return Some(Ok(()));
    }
    if TRUE_PTR.get(py).is_some_and(|&p| ptr == p) {
        1_u8.hash(hasher);
        true.hash(hasher);
        return Some(Ok(()));
    }
    if FALSE_PTR.get(py).is_some_and(|&p| ptr == p) {
        1_u8.hash(hasher);
        false.hash(hasher);
        return Some(Ok(()));
    }

    if val.is_exact_instance_of::<PyString>()
        || val.is_exact_instance_of::<PyInt>()
        || val.is_exact_instance_of::<PyFloat>()
    {
        7_u8.hash(hasher);
        ptr.hash(hasher);
        return Some(Ok(()));
    }

    if let Ok(tuple) = val.cast_exact::<PyTuple>() {
        9_u8.hash(hasher);
        tuple.len().hash(hasher);
        for item in tuple.iter_borrowed() {
            match hash_value_fast(py, &item, hasher, remaining, depth - 1) {
                Some(Ok(())) => {}
                other => return other,
            }
        }
        return Some(Ok(()));
    }

    if let Ok(list) = val.cast_exact::<PyList>() {
        8_u8.hash(hasher);
        list.len().hash(hasher);
        for item in list.iter() {
            match hash_value_fast(py, &item, hasher, remaining, depth - 1) {
                Some(Ok(())) => {}
                other => return other,
            }
        }
        return Some(Ok(()));
    }

    if let Ok(dict) = val.cast_exact::<PyDict>() {
        10_u8.hash(hasher);
        dict.len().hash(hasher);
        for (k, v) in dict.iter() {
            match hash_value_fast(py, &k, hasher, remaining, depth - 1) {
                Some(Ok(())) => {}
                other => return other,
            }
            match hash_value_fast(py, &v, hasher, remaining, depth - 1) {
                Some(Ok(())) => {}
                other => return other,
            }
        }
        return Some(Ok(()));
    }

    if let Ok(comp) = val.cast::<RustComponent>() {
        let Ok(comp_ref) = comp.try_borrow() else {
            return None;
        };
        let comp_tp = comp_ref.type_ptr;
        11_u8.hash(hasher);
        return hash_component_fast(py, comp_tp, &comp_ref, hasher, remaining, depth - 1);
    }

    Some(Err(()))
}

struct FlatKeyBuilder {
    remaining_values: usize,
    ops: Vec<FlatKeyOp>,
    ptr_pool: Vec<usize>,
    owners: Vec<Py<PyAny>>,
    kw_names: Vec<Py<PyString>>,
    slow_values: Vec<SlowCacheValue>,
    hasher: CacheKeyHasher,
}

#[inline]
fn is_identity_match_value(val: &Bound<'_, PyAny>) -> bool {
    val.is_none()
        || val.is_exact_instance_of::<PyBool>()
        || val.is_exact_instance_of::<PyString>()
        || val.is_exact_instance_of::<PyInt>()
        || val.is_exact_instance_of::<PyFloat>()
}

fn try_build_clean_str_snapshot(
    val: &Bound<'_, PyAny>,
    depth: usize,
) -> PyResult<Option<Py<PyAny>>> {
    if depth == 0 {
        return Ok(None);
    }
    let py = val.py();
    if let Ok(s) = val.cast_exact::<PyString>() {
        if s.to_str().is_ok_and(is_clean_html_str) {
            return Ok(Some(val.clone().unbind()));
        }
        return Ok(None);
    }
    if let Ok(list) = val.cast_exact::<PyList>() {
        let mut items = Vec::with_capacity(list.len());
        for item in list.iter() {
            let Some(snap_item) = try_build_clean_str_snapshot(&item, depth - 1)? else {
                return Ok(None);
            };
            items.push(snap_item);
        }
        return Ok(Some(PyList::new(py, items)?.unbind().into_any()));
    }
    if let Ok(dict) = val.cast_exact::<PyDict>() {
        let snap_dict = PyDict::new(py);
        for (k, v) in dict.iter() {
            let Some(snap_k) = try_build_clean_str_snapshot(&k, depth - 1)? else {
                return Ok(None);
            };
            let Some(snap_v) = try_build_clean_str_snapshot(&v, depth - 1)? else {
                return Ok(None);
            };
            snap_dict.set_item(snap_k, snap_v)?;
        }
        return Ok(Some(snap_dict.unbind().into_any()));
    }
    if let Ok(tuple) = val.cast_exact::<PyTuple>() {
        let mut items = Vec::with_capacity(tuple.len());
        for item in tuple.iter_borrowed() {
            let Some(snap_item) = try_build_clean_str_snapshot(&item, depth - 1)? else {
                return Ok(None);
            };
            items.push(snap_item);
        }
        return Ok(Some(PyTuple::new(py, items)?.unbind().into_any()));
    }
    Ok(None)
}

fn build_fast_key_match(
    py: Python<'_>,
    slf: &Bound<'_, RustComponent>,
    has_slow: bool,
) -> PyResult<FastKeyMatch> {
    if has_slow {
        return Ok(FastKeyMatch::General);
    }
    let (args, fast_children) = {
        let borrowed = slf.borrow();
        if !borrowed.kwargs.is_empty() {
            return Ok(FastKeyMatch::General);
        }
        let children_slice = borrowed.children.as_slice();
        let mut fast_children: SmallVec<[usize; 2]> = SmallVec::with_capacity(children_slice.len());
        for child in children_slice {
            if !is_identity_match_value(child.bind(py)) {
                return Ok(FastKeyMatch::General);
            }
            fast_children.push(child.as_ptr() as usize);
        }
        let mut all_identity = true;
        let mut fast_ptrs: SmallVec<[usize; 4]> = SmallVec::with_capacity(borrowed.args.len());
        for arg in &borrowed.args {
            if !is_identity_match_value(arg.bind(py)) {
                all_identity = false;
                break;
            }
            fast_ptrs.push(arg.as_ptr() as usize);
        }
        if all_identity {
            return Ok(FastKeyMatch::PureIdentity {
                args: fast_ptrs,
                children: fast_children,
            });
        }
        (clone_args(py, &borrowed.args), fast_children)
    };

    let mut fast_args: SmallVec<[FastArgMatcher; 4]> = SmallVec::with_capacity(args.len());
    let mut snapshot_count = 0usize;
    for arg in &args {
        let arg_bound = arg.bind(py);
        if is_identity_match_value(arg_bound) {
            fast_args.push(FastArgMatcher::Identity(arg.as_ptr() as usize));
        } else if snapshot_count < 2 {
            if let Some(snap) = try_build_clean_str_snapshot(arg_bound, MAX_RENDER_CACHE_KEY_DEPTH)?
            {
                snapshot_count += 1;
                fast_args.push(FastArgMatcher::SnapshotEq(snap));
            } else {
                return Ok(FastKeyMatch::General);
            }
        } else {
            return Ok(FastKeyMatch::General);
        }
    }
    if (1..=2).contains(&snapshot_count) {
        Ok(FastKeyMatch::SnapshotArgs {
            args: fast_args,
            children: fast_children,
        })
    } else {
        Ok(FastKeyMatch::General)
    }
}

fn render_cache_key(slf: &Bound<'_, RustComponent>) -> PyResult<Option<FlatRenderCacheKey>> {
    let py = slf.py();
    let mut builder = FlatKeyBuilder {
        remaining_values: MAX_RENDER_CACHE_KEY_VALUES,
        ops: Vec::with_capacity(16),
        ptr_pool: Vec::new(),
        owners: Vec::with_capacity(8),
        kw_names: Vec::new(),
        slow_values: Vec::new(),
        hasher: CacheKeyHasher::default(),
    };
    let (type_ptr, nargs, nkwargs, nchildren) = {
        let borrowed = slf.borrow();
        (
            borrowed.type_ptr,
            borrowed.args.len() as u16,
            borrowed.kwargs.len() as u16,
            borrowed.children.len() as u16,
        )
    };
    if !builder.build_component(slf, MAX_RENDER_CACHE_KEY_DEPTH)? {
        return Ok(None);
    }
    let has_slow = !builder.slow_values.is_empty();
    let fast_match = build_fast_key_match(py, slf, has_slow)?;
    Ok(Some(FlatRenderCacheKey {
        fingerprint: builder.hasher.finish(),
        type_ptr,
        nargs,
        nkwargs,
        nchildren,
        has_slow,
        fast_match,
        ops: builder.ops.into_boxed_slice(),
        ptr_pool: builder.ptr_pool.into_boxed_slice(),
        _owners: builder.owners.into_boxed_slice(),
        kw_names: builder.kw_names.into_boxed_slice(),
        slow_values: builder.slow_values.into_boxed_slice(),
    }))
}

impl FlatKeyBuilder {
    #[inline]
    fn spend_value(&mut self) -> Option<()> {
        if self.remaining_values == 0 {
            return None;
        }
        self.remaining_values -= 1;
        Some(())
    }

    #[inline]
    fn try_collapse_identities(
        &mut self,
        ops_start: usize,
        expected_items: usize,
        is_dict: bool,
        make_op: impl FnOnce(u32, u16) -> FlatKeyOp,
    ) {
        let count = if is_dict {
            expected_items.saturating_mul(2)
        } else {
            expected_items
        };
        if expected_items <= u16::MAX as usize
            && self.ops.len() == ops_start + 1 + count
            && self.ops[ops_start + 1..]
                .iter()
                .all(|op| matches!(op, FlatKeyOp::Identity(_)))
            && u32::try_from(self.ptr_pool.len()).is_ok()
        {
            let start = self.ptr_pool.len() as u32;
            for op in &self.ops[ops_start + 1..] {
                if let FlatKeyOp::Identity(ptr) = op {
                    self.ptr_pool.push(*ptr);
                }
            }
            self.ops.truncate(ops_start);
            self.ops.push(make_op(start, expected_items as u16));
        }
    }

    fn build_component(&mut self, slf: &Bound<'_, RustComponent>, depth: usize) -> PyResult<bool> {
        let py = slf.py();
        let (type_ptr, args, kwargs, children) = {
            let borrowed = slf.borrow();
            (
                borrowed.type_ptr,
                clone_args(py, &borrowed.args),
                clone_kwarg_vec(py, borrowed.kwargs.as_slice()),
                clone_py_vec(py, borrowed.children.as_slice()),
            )
        };
        type_ptr.hash(&mut self.hasher);
        args.len().hash(&mut self.hasher);
        for arg in &args {
            if !self.build_value(arg.bind(py), depth)? {
                return Ok(false);
            }
        }
        kwargs.len().hash(&mut self.hasher);
        for (name, value) in &kwargs {
            let name_bound = name.bind(py);
            if let Ok(s) = name_bound.to_str() {
                s.hash(&mut self.hasher);
            } else {
                name_bound.to_string_lossy().as_ref().hash(&mut self.hasher);
            }
            let kw_idx = self.kw_names.len() as u32;
            self.kw_names.push(name.clone_ref(py));
            self.ops.push(FlatKeyOp::KwName(kw_idx));
            if !self.build_value(value.bind(py), depth)? {
                return Ok(false);
            }
        }
        children.len().hash(&mut self.hasher);
        for child in &children {
            if !self.build_value(child.bind(py), depth)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn build_value(&mut self, value: &Bound<'_, PyAny>, depth: usize) -> PyResult<bool> {
        if depth == 0 || self.spend_value().is_none() {
            return Ok(false);
        }

        let py = value.py();
        if value.is_none() {
            0_u8.hash(&mut self.hasher);
            self.ops.push(FlatKeyOp::None);
            return Ok(true);
        }

        if value.is_exact_instance_of::<PyBool>() {
            let b: bool = value.extract()?;
            1_u8.hash(&mut self.hasher);
            b.hash(&mut self.hasher);
            self.ops.push(FlatKeyOp::Bool(b));
            return Ok(true);
        }

        if value.is_exact_instance_of::<PyString>()
            || value.is_exact_instance_of::<PyInt>()
            || value.is_exact_instance_of::<PyFloat>()
        {
            let ptr = value.as_ptr() as usize;
            7_u8.hash(&mut self.hasher);
            ptr.hash(&mut self.hasher);
            self.ops.push(FlatKeyOp::Identity(ptr));
            self.owners.push(value.clone().unbind());
            return Ok(true);
        }

        if let Ok(value_bool) = value.cast::<PyBool>() {
            let b: bool = value_bool.extract()?;
            1_u8.hash(&mut self.hasher);
            b.hash(&mut self.hasher);
            self.ops.push(FlatKeyOp::Bool(b));
            return Ok(true);
        }

        if let Ok(value_string) = value.cast::<PyString>() {
            let string = value_string.to_string_lossy().into_owned();
            let idx = self.slow_values.len() as u32;
            if is_safe_or_markup_value(py, value)? {
                6_u8.hash(&mut self.hasher);
                string.hash(&mut self.hasher);
                self.slow_values.push(SlowCacheValue::SafeStr(string));
            } else {
                5_u8.hash(&mut self.hasher);
                string.hash(&mut self.hasher);
                self.slow_values.push(SlowCacheValue::Str(string));
            }
            self.ops.push(FlatKeyOp::Slow(idx));
            return Ok(true);
        }

        if let Ok(value_int) = value.cast::<PyInt>() {
            let idx = self.slow_values.len() as u32;
            if let Ok(value_i64) = value_int.extract::<i64>() {
                3_u8.hash(&mut self.hasher);
                value_i64.hash(&mut self.hasher);
                self.slow_values.push(SlowCacheValue::Int64(value_i64));
            } else {
                let s = value.str()?.to_string_lossy().into_owned();
                2_u8.hash(&mut self.hasher);
                s.hash(&mut self.hasher);
                self.slow_values.push(SlowCacheValue::Int(s));
            }
            self.ops.push(FlatKeyOp::Slow(idx));
            return Ok(true);
        }

        if value.cast::<PyFloat>().is_ok() {
            let s = value.repr()?.to_string_lossy().into_owned();
            let idx = self.slow_values.len() as u32;
            4_u8.hash(&mut self.hasher);
            s.hash(&mut self.hasher);
            self.slow_values.push(SlowCacheValue::Float(s));
            self.ops.push(FlatKeyOp::Slow(idx));
            return Ok(true);
        }

        if let Ok(component) = value.cast::<RustComponent>() {
            11_u8.hash(&mut self.hasher);
            let (tp, nargs, nkwargs, nchildren) = {
                let borrowed = component.borrow();
                (
                    borrowed.type_ptr,
                    borrowed.args.len() as u16,
                    borrowed.kwargs.len() as u16,
                    borrowed.children.len() as u16,
                )
            };
            self.ops.push(FlatKeyOp::Component {
                type_ptr: tp,
                nargs,
                nkwargs,
                nchildren,
            });
            return self.build_component(component, depth - 1);
        }

        if let Ok(tuple) = value.cast_exact::<PyTuple>() {
            let len = tuple.len();
            9_u8.hash(&mut self.hasher);
            len.hash(&mut self.hasher);
            let ops_start = self.ops.len();
            self.ops.push(FlatKeyOp::Tuple(len as u32));
            for item in tuple.iter_borrowed() {
                if !self.build_value(&item, depth - 1)? {
                    return Ok(false);
                }
            }
            self.try_collapse_identities(ops_start, len, false, |start, count| {
                FlatKeyOp::TupleOfIdentities { start, len: count }
            });
            return Ok(true);
        }

        if let Ok(list) = value.cast_exact::<PyList>() {
            let len = list.len();
            8_u8.hash(&mut self.hasher);
            len.hash(&mut self.hasher);
            let ops_start = self.ops.len();
            self.ops.push(FlatKeyOp::List(len as u32));
            for item in list.iter() {
                if !self.build_value(&item, depth - 1)? {
                    return Ok(false);
                }
            }
            self.try_collapse_identities(ops_start, len, false, |start, count| {
                FlatKeyOp::ListOfIdentities { start, len: count }
            });
            return Ok(true);
        }

        if let Ok(dict) = value.cast_exact::<PyDict>() {
            let len = dict.len();
            10_u8.hash(&mut self.hasher);
            len.hash(&mut self.hasher);
            let ops_start = self.ops.len();
            self.ops.push(FlatKeyOp::Dict(len as u32));
            for (key, item_value) in dict.iter() {
                if !self.build_value(&key, depth - 1)?
                    || !self.build_value(&item_value, depth - 1)?
                {
                    return Ok(false);
                }
            }
            self.try_collapse_identities(ops_start, len, true, |start, count| {
                FlatKeyOp::DictOfIdentities { start, len: count }
            });
            return Ok(true);
        }

        Ok(false)
    }
}

fn render_children(slf: &Bound<'_, RustComponent>) -> PyResult<Py<PyAny>> {
    let py = slf.py();
    let mut buf = take_render_buf();
    if let Err(err) = render_children_into(slf, &mut buf) {
        restore_render_buf(buf);
        return Err(err);
    }
    let res = if buf.is_empty() {
        safe_empty(py)
    } else {
        safe_from_str(py, &buf)
    };
    restore_render_buf(buf);
    res
}

enum ChildSnapshot {
    One(Py<PyAny>),
    Many(SmallVec<[Py<PyAny>; 4]>),
}

fn render_children_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    let children = {
        let borrowed = slf.borrow();
        match borrowed.children.as_slice() {
            [] => return Ok(()),
            [one] => ChildSnapshot::One(one.clone_ref(py)),
            children_slice => ChildSnapshot::Many(clone_py_vec(py, children_slice)),
        }
    };
    match children {
        ChildSnapshot::One(one) => render_child_into(py, &one, out)?,
        ChildSnapshot::Many(children) => {
            for child in children {
                render_child_into(py, &child, out)?;
            }
        }
    }
    Ok(())
}

#[inline]
fn render_child_into(py: Python<'_>, child: &Py<PyAny>, rendered: &mut String) -> PyResult<()> {
    let bound = child.bind(py);
    if bound.is_none() {
        return Ok(());
    }
    if bound.is_exact_instance_of::<PyString>() {
        let s = bound.cast::<PyString>()?;
        if let Ok(text) = s.to_str() {
            escape_str_into(text, rendered);
        } else {
            escape_str_into(&s.to_string_lossy(), rendered);
        }
        return Ok(());
    }
    render_value_into(bound, rendered)
}

#[inline]
fn render_value_into(value: &Bound<'_, PyAny>, out: &mut String) -> PyResult<()> {
    if let Ok(component) = value.cast::<RustComponent>() {
        return render_instance_into(component, out);
    }
    escape_to_buffer(value, out)
}

fn render_element_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    let type_ptr;
    let name;
    {
        let borrowed = slf.borrow();
        type_ptr = borrowed.type_ptr;
        if borrowed.kwargs.is_empty() {
            if let InlineChildren::One([child]) = &borrowed.children {
                if let Ok(s) = child.bind(py).cast_exact::<PyString>() {
                    let owned;
                    let text = if let Ok(t) = s.to_str() {
                        t
                    } else {
                        owned = s.to_string_lossy();
                        owned.as_ref()
                    };
                    return with_class_metadata_by_ptr(type_ptr, slf, |m| {
                        out.push('<');
                        out.push_str(&m.name);
                        out.push('>');
                        escape_str_into(text, out);
                        out.push_str("</");
                        out.push_str(&m.name);
                        out.push('>');
                    });
                }
            }
        }
        name = with_class_metadata_by_ptr(type_ptr, slf, |m| m.name.clone())?;
        out.push('<');
        out.push_str(&name);
        if !borrowed.kwargs.is_empty() {
            let kw_slice = borrowed.kwargs.as_slice();
            if simple_attribute_values(py, kw_slice) {
                render_attributes_into(py, kw_slice, out)?;
            } else {
                let kwargs = clone_kwarg_vec(py, kw_slice);
                drop(borrowed);
                render_attributes_into(py, &kwargs, out)?;
                out.push('>');
                render_children_into(slf, out)?;
                out.push_str("</");
                out.push_str(&name);
                out.push('>');
                return Ok(());
            }
        }
    }
    out.push('>');
    render_children_into(slf, out)?;
    out.push_str("</");
    out.push_str(&name);
    out.push('>');
    Ok(())
}

fn render_void_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    let borrowed = slf.borrow();
    let type_ptr = borrowed.type_ptr;
    if borrowed.kwargs.is_empty() {
        return with_class_metadata_by_ptr(type_ptr, slf, |m| {
            out.push('<');
            out.push_str(&m.name);
            out.push_str(" />");
        });
    }
    let kw_slice = borrowed.kwargs.as_slice();
    if simple_attribute_values(py, kw_slice) {
        return with_class_metadata_by_ptr(type_ptr, slf, |m| {
            out.push('<');
            out.push_str(&m.name);
            render_attributes_into(py, kw_slice, out)?;
            out.push_str(" />");
            Ok(())
        })?;
    }
    let name = with_class_metadata_by_ptr(type_ptr, slf, |m| m.name.clone())?;
    let kwargs = clone_kwarg_vec(py, kw_slice);
    drop(borrowed);
    out.push('<');
    out.push_str(&name);
    render_attributes_into(py, &kwargs, out)?;
    out.push_str(" />");
    Ok(())
}

#[inline]
fn simple_attribute_values(py: Python<'_>, values: &[(Py<PyString>, Py<PyAny>)]) -> bool {
    values
        .iter()
        .all(|(_, value)| simple_attribute_value(value.bind(py), 8))
}

#[inline]
fn simple_attribute_value(value: &Bound<'_, PyAny>, depth: usize) -> bool {
    if depth == 0 {
        return false;
    }

    if value.is_none()
        || value.is_exact_instance_of::<PyBool>()
        || value.is_exact_instance_of::<PyInt>()
        || value.is_exact_instance_of::<PyFloat>()
        || value.is_exact_instance_of::<PyString>()
    {
        return true;
    }

    if value.is_exact_instance_of::<PyTuple>() {
        if let Ok(tuple) = value.cast::<PyTuple>() {
            return tuple
                .iter_borrowed()
                .all(|item| simple_attribute_value(&item, depth - 1));
        }
    }

    if value.is_exact_instance_of::<PyList>() {
        if let Ok(list) = value.cast::<PyList>() {
            return list
                .iter()
                .all(|item| simple_attribute_value(&item, depth - 1));
        }
    }

    false
}

#[inline]
fn call_func_positional(
    py: Python<'_>,
    func: &Bound<'_, PyAny>,
    args: &[Py<PyAny>],
) -> PyResult<Py<PyAny>> {
    match args {
        [] => func.call0().map(Bound::unbind),
        [a0] => func.call1((a0.bind(py),)).map(Bound::unbind),
        [a0, a1] => func.call1((a0.bind(py), a1.bind(py))).map(Bound::unbind),
        [a0, a1, a2] => func
            .call1((a0.bind(py), a1.bind(py), a2.bind(py)))
            .map(Bound::unbind),
        [a0, a1, a2, a3] => func
            .call1((a0.bind(py), a1.bind(py), a2.bind(py), a3.bind(py)))
            .map(Bound::unbind),
        _ => {
            let tuple = PyTuple::new(py, args.iter().map(|a| a.bind(py)))?;
            func.call(&tuple, None).map(Bound::unbind)
        }
    }
}

fn call_func_component(slf: &Bound<'_, RustComponent>) -> PyResult<Py<PyAny>> {
    let py = slf.py();
    let type_ptr = slf.borrow().type_ptr;
    let (func, pass_children, children_positional_index) = with_class_metadata_by_ptr(type_ptr, slf, |m| {
        (
            m.func.as_ref().map(|f| f.clone_ref(py)),
            m.pass_children,
            m.children_positional_index,
        )
    })?;
    let func = func.ok_or_else(|| PyAttributeError::new_err("function component has no callable"))?;

    {
        let borrowed = slf.borrow();
        if !pass_children && borrowed.kwargs.is_empty() {
            let args = clone_args(py, &borrowed.args);
            drop(borrowed);
            return call_func_positional(py, func.bind(py), &args);
        }
    }

    let (mut args, kwargs) = {
        let borrowed = slf.borrow();
        (
            clone_args(py, &borrowed.args),
            clone_kwarg_vec(py, borrowed.kwargs.as_slice()),
        )
    };

    let children = if pass_children {
        Some(render_children(slf)?)
    } else {
        None
    };
    if let (Some(index), Some(children)) = (children_positional_index, &children) {
        args.insert(index, children.clone_ref(py));
    }

    if kwargs.is_empty() && (!pass_children || children_positional_index.is_some()) {
        return call_func_positional(py, func.bind(py), &args);
    }

    let args_tuple = PyTuple::new(py, args)?;
    let call_kwargs = dict_from_py_items(py, &kwargs)?;
    if pass_children && children_positional_index.is_none() {
        let children_val = children
            .as_ref()
            .expect("children must be rendered when pass_children is true");
        if let Some(children_key) = CHILDREN_ATTR_NAME.get(py) {
            call_kwargs.set_item(children_key.bind(py), children_val)?;
        } else {
            call_kwargs.set_item("children", children_val)?;
        }
    }
    func.bind(py)
        .call(&args_tuple, Some(&call_kwargs))
        .map(Bound::unbind)
}

fn render_func_component_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    let content = call_func_component(slf)?;
    render_value_into(content.bind(py), out)
}

fn render_class_component_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    let type_ptr = slf.borrow().type_ptr;
    let pass_children = with_class_metadata_by_ptr(type_ptr, slf, |m| m.pass_children)?;
    let user_instance = get_or_create_user_instance(slf)?;
    let content = if pass_children {
        user_instance
            .bind(py)
            .call_method1("render", (render_children(slf)?,))?
    } else {
        user_instance.bind(py).call_method0("render")?
    };
    render_value_into(&content, out)
}

fn render_comment_into(slf: &Bound<'_, RustComponent>, out: &mut String) -> PyResult<()> {
    let py = slf.py();
    out.push_str("<-- ");
    for child in slf.borrow().children.as_slice() {
        out.push_str(&child.bind(py).str()?.to_string_lossy());
    }
    out.push_str(" -->");
    Ok(())
}

fn get_or_create_user_instance(slf: &Bound<'_, RustComponent>) -> PyResult<Py<PyAny>> {
    let py = slf.py();
    let type_ptr = {
        let borrowed = slf.borrow();
        if let Some(extra) = &borrowed.extra {
            if let Some(instance) = &extra.user_instance {
                return Ok(instance.clone_ref(py));
            }
        }
        borrowed.type_ptr
    };
    let user_class = with_class_metadata_by_ptr(type_ptr, slf, |m| {
        m.user_class.as_ref().map(|c| c.clone_ref(py))
    })?
    .ok_or_else(|| PyAttributeError::new_err("class component has no class"))?;

    let (args, kwargs) = {
        let borrowed = slf.borrow();
        (
            clone_py_vec(py, &borrowed.args),
            clone_kwarg_vec(py, borrowed.kwargs.as_slice()),
        )
    };
    let args = PyTuple::new(py, args)?;
    let kwargs = dict_from_py_items(py, &kwargs)?;
    let instance = user_class.bind(py).call(&args, Some(&kwargs))?.unbind();
    slf.borrow_mut().extra_mut().user_instance = Some(instance.clone_ref(py));
    Ok(instance)
}

fn validate_list_children_flag(
    py: Python<'_>,
    list_only: bool,
    children: &[Py<PyAny>],
) -> PyResult<()> {
    if !list_only {
        return Ok(());
    }

    let error_message = "List element children must be <li>";
    for child in children {
        let child = child.bind(py);
        if let Ok(component) = child.cast::<RustComponent>() {
            let (kind, type_ptr) = {
                let borrowed = component.borrow();
                (borrowed.kind, borrowed.type_ptr)
            };
            if kind == ComponentKind::Element
                && with_class_metadata_by_ptr(type_ptr, component, |m| m.name.as_ref() == "li")?
            {
                continue;
            }
        }

        let rendered = child.str()?.to_string_lossy().trim().to_string();
        if !(rendered.starts_with("<li") && rendered.ends_with("</li>")) {
            return Err(PyAssertionError::new_err(error_message));
        }
    }
    Ok(())
}

fn children_from_value(value: &Bound<'_, PyAny>) -> PyResult<InlineChildren> {
    let py = value.py();

    if value.is_exact_instance_of::<PyString>()
        || value.is_none()
        || value.is_exact_instance_of::<PyInt>()
        || value.is_exact_instance_of::<PyFloat>()
        || value.is_exact_instance_of::<PyBool>()
        || value.is_instance_of::<RustComponent>()
    {
        return Ok(InlineChildren::One([value.clone().unbind()]));
    }

    if let Ok(list) = value.cast_exact::<PyList>() {
        let mut children = Children::with_capacity(list.len());
        for item in list.iter() {
            children.push(item.unbind());
        }
        return Ok(InlineChildren::from_vec(children));
    }

    if let Ok(tuple) = value.cast_exact::<PyTuple>() {
        let mut children = Children::with_capacity(tuple.len());
        for item in tuple.iter_borrowed() {
            children.push(item.to_owned().unbind());
        }
        return Ok(InlineChildren::from_vec(children));
    }

    if value.cast::<PyString>().is_ok() {
        return Ok(InlineChildren::One([value.clone().unbind()]));
    }

    let iterator = match PyIterator::from_object(value) {
        Ok(iterator) => iterator,
        Err(error) if error.is_instance_of::<PyTypeError>(py) => {
            return Ok(InlineChildren::One([value.clone().unbind()]));
        }
        Err(error) => return Err(error),
    };
    let mut children = Children::new();
    for child in iterator {
        children.push(child?.unbind());
    }
    Ok(InlineChildren::from_vec(children))
}

pub fn get_bound_args_object(slf: &Bound<'_, RustComponent>) -> PyResult<Py<PyAny>> {
    let py = slf.py();
    {
        let borrowed = slf.borrow();
        if let Some(extra) = &borrowed.extra {
            if let Some(bound_args) = &extra.bound_args {
                return Ok(bound_args.clone_ref(py));
            }
        }
    }

    let (type_ptr, args, kwargs) = {
        let borrowed = slf.borrow();
        (
            borrowed.type_ptr,
            clone_py_vec(py, &borrowed.args),
            clone_kwarg_vec(py, borrowed.kwargs.as_slice()),
        )
    };
    let cls = with_class_metadata_by_ptr(type_ptr, slf, |m| m._cls_owner.clone_ref(py))?;
    let args = PyTuple::new(py, args)?;
    let kwargs = dict_from_py_items(py, &kwargs)?;
    let bound_args = bind_args(cls.bind(py), &args, Some(&kwargs))?.unbind();
    slf.borrow_mut().extra_mut().bound_args = Some(bound_args.clone_ref(py));
    Ok(bound_args)
}

fn bind_args<'py>(
    cls: &Bound<'py, PyType>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let sig = cls.getattr("_sig")?;
    let bound = sig.call_method("bind", args, kwargs)?;
    bound.call_method0("apply_defaults")?;
    Ok(bound)
}

fn contains_python_keyword(kwargs: &Bound<'_, PyDict>) -> PyResult<bool> {
    for key in kwargs.keys() {
        if key.is_exact_instance_of::<PyString>() {
            if let Ok(name) = key.cast::<PyString>()?.to_str() {
                if is_python_keyword(name) {
                    return Ok(true);
                }
                continue;
            }
        }
        let name: String = key.extract()?;
        if is_python_keyword(&name) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn check_keywords(func: &Bound<'_, PyAny>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<()> {
    let func_name = match func.getattr("__qualname__") {
        Ok(value) if !value.is_none() => value.extract()?,
        _ => match func.getattr("__name__") {
            Ok(value) if !value.is_none() => value.extract()?,
            _ => String::from("<unknown>"),
        },
    };
    let module_name = match func.getattr("__module__") {
        Ok(value) if !value.is_none() => value.extract()?,
        _ => String::from("compone"),
    };
    check_keywords_for_name(kwargs, &module_name, &func_name)
}

fn check_keywords_for_name(
    kwargs: Option<&Bound<'_, PyDict>>,
    module_name: &str,
    func_name: &str,
) -> PyResult<()> {
    let Some(kwargs) = kwargs else {
        return Ok(());
    };
    if kwargs.is_empty() {
        return Ok(());
    }

    for key in kwargs.keys() {
        let name: String = key.extract()?;
        if is_python_keyword(&name) {
            return Err(PySyntaxError::new_err(format!(
                "keyword: {name:?} cannot be used as argument name in {module_name}.{func_name}, use an underscore at the end instead"
            )));
        }
    }

    Ok(())
}

pub fn build_props_dict<'py>(slf: &Bound<'py, RustComponent>) -> PyResult<Bound<'py, PyDict>> {
    let py = slf.py();
    let props = PyDict::new(py);
    let type_ptr = slf.borrow().type_ptr;
    let positional_py_args =
        with_class_metadata_by_ptr(type_ptr, slf, |m| m.positional_py_args.clone())?;
    let borrowed = slf.borrow();
    for (key, value) in positional_py_args.iter().zip(&borrowed.args) {
        if !value.bind(py).is_none() {
            props.set_item(key.bind(py), value.bind(py))?;
        }
    }

    for (key, value) in borrowed.kwargs.as_slice() {
        if !value.bind(py).is_none() {
            props.set_item(key.bind(py), value.bind(py))?;
        }
    }
    Ok(props)
}

fn check_common_props(slf: &Bound<'_, RustComponent>, kwargs: &Bound<'_, PyDict>) -> PyResult<()> {
    let props = build_props_dict(slf)?;
    let mut has_common = false;
    for key in kwargs.keys() {
        if props.contains(&key)? {
            has_common = true;
            break;
        }
    }

    if has_common {
        return Ok(());
    }

    let mut kwargs_list = Vec::with_capacity(kwargs.len());
    for key in kwargs.keys() {
        kwargs_list.push(key.repr()?.extract::<String>()?);
    }
    let repr = slf.as_any().repr()?.extract::<String>()?;
    Err(PyTypeError::new_err(format!(
        "{repr} has no existing props for {}",
        kwargs_list.join(", ")
    )))
}

fn make_new(slf: &Bound<'_, RustComponent>, new_arguments: &Bound<'_, PyDict>) -> PyResult<Py<PyAny>> {
    let py = slf.py();
    let copy_module = py.import("copy")?;
    let type_ptr = slf.borrow().type_ptr;
    let (cls_owner, positional_args) = with_class_metadata_by_ptr(type_ptr, slf, |m| {
        (m._cls_owner.clone_ref(py), m.positional_args.clone())
    })?;
    let (mut args, mut kwargs) = {
        let borrowed = slf.borrow();
        (
            copy_py_vec(py, &copy_module, &borrowed.args)?,
            copy_kwarg_vec(py, &copy_module, borrowed.kwargs.as_slice())?,
        )
    };

    for (key, value) in new_arguments.iter() {
        let key_py = key.cast::<PyString>()?.clone().unbind();
        let key_str: String = key.extract()?;
        let mut handled = false;
        if let Some(index) = positional_args.iter().position(|name| name == &key_str) {
            args[index] = value.clone().unbind();
            handled = true;
        }
        if let Some((_, existing)) = kwargs.iter_mut().find(|(name, _)| {
            if name.as_ptr() == key_py.as_ptr() {
                return true;
            }
            name.bind(py).to_str().ok() == Some(key_str.as_str())
        }) {
            *existing = value.clone().unbind();
            handled = true;
        }
        if !handled && !positional_args.contains(&key_str) {
            kwargs.push((key_py, value.clone().unbind()));
        }
    }

    let args = PyTuple::new(py, args.iter().map(|arg| arg.bind(py).clone()))?;
    let kwargs = dict_from_py_items(py, &kwargs)?;
    cls_owner
        .bind(py)
        .call(&args, Some(&kwargs))
        .map(Bound::unbind)
}

pub fn empty_signature(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let inspect = py.import("inspect")?;
    let parameter_cls = inspect.getattr("Parameter")?;
    let var_keyword = parameter_cls.getattr("VAR_KEYWORD")?;
    let param = parameter_cls.call1(("kwargs", var_keyword))?;
    let params = PyList::new(py, [param])?;
    inspect.getattr("Signature")?.call1((params,)).map(Bound::unbind)
}

pub fn empty_param_specs(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let specs = PyList::empty(py);
    let spec = PyTuple::new(
        py,
        [
            "kwargs".into_pyobject(py)?.into_any().unbind(),
            3_u8.into_pyobject(py)?.into_any().unbind(),
            PyBool::new(py, false).to_owned().into_any().unbind(),
            py.None(),
        ],
    )?;
    specs.append(spec)?;
    Ok(specs.unbind().into_any())
}

pub fn make_dynamic_class(
    py: Python<'_>,
    name: &str,
    module: &str,
    attrs: &Bound<'_, PyDict>,
) -> PyResult<Py<PyAny>> {
    let base = py.get_type::<RustComponent>();
    make_dynamic_subclass(py, name, module, base.as_any(), attrs)
}

pub fn make_dynamic_subclass(
    py: Python<'_>,
    name: &str,
    module: &str,
    base: &Bound<'_, PyAny>,
    attrs: &Bound<'_, PyDict>,
) -> PyResult<Py<PyAny>> {
    let builtins = py.import("builtins")?;
    let type_ = builtins.getattr("type")?;
    let bases = PyTuple::new(py, [base])?;
    attrs.set_item("__module__", module)?;
    let is_component_base = base
        .cast::<PyType>()
        .ok()
        .is_some_and(|t| t.is_subclass(&py.get_type::<RustComponent>()).unwrap_or(false));
    if is_component_base && !attrs.contains("__slots__")? {
        attrs.set_item("__slots__", PyTuple::empty(py))?;
    }
    type_.call1((name, bases, attrs)).map(Bound::unbind)
}

#[pyfunction]
pub fn Component(func_or_class: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = func_or_class.py();
    let inspect = py.import("inspect")?;
    let functools = py.import("functools")?;
    let is_function: bool = inspect
        .getattr("isfunction")?
        .call1((func_or_class,))?
        .extract()?;
    let lru_wrapper = functools.getattr("_lru_cache_wrapper")?;
    let is_lru: bool = func_or_class.is_instance(&lru_wrapper)?;

    if is_function || is_lru {
        make_func_component(func_or_class)
    } else {
        let is_class: bool = inspect
            .getattr("isclass")?
            .call1((func_or_class,))?
            .extract()?;
        if is_class {
            make_class_component(func_or_class)
        } else {
            Err(PyTypeError::new_err(
                "Components can only be classes or functions",
            ))
        }
    }
}

pub(crate) fn make_func_component(func: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = func.py();
    let (orig_sig, positional_args) = make_sig(func)?;
    let (parameters, pass_children, children_positional_index, var_keyword) =
        filter_signature(&orig_sig, |name| name != "children", true)?;
    let param_specs = build_param_specs(parameters.bind(py))?;
    let sig = py
        .import("inspect")?
        .getattr("Signature")?
        .call1((parameters.bind(py),))?;
    let attrs = PyDict::new(py);
    attrs.set_item("_kind", "func")?;
    attrs.set_item("_func", func)?;
    attrs.set_item("_sig", sig)?;
    attrs.set_item("_param_specs", param_specs)?;
    attrs.set_item("_positional_args", positional_args)?;
    attrs.set_item("_var_keyword", var_keyword)?;
    attrs.set_item("_pass_children", pass_children)?;
    attrs.set_item("_children_positional_index", children_positional_index)?;
    let name: String = func.getattr("__name__")?.extract()?;
    let module: String = func.getattr("__module__")?.extract()?;
    make_dynamic_class(py, &name, &module, &attrs)
}

fn make_class_component(user_class: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    if !user_class.hasattr("render")? {
        let name: String = user_class.getattr("__name__")?.extract()?;
        return Err(PyTypeError::new_err(format!(
            "{name} doesn't have a .render() method."
        )));
    }

    let py = user_class.py();
    let init = user_class.getattr("__init__")?;
    let (orig_sig, positional_args) = make_sig(&init)?;
    let (parameters, _, _, var_keyword) = filter_signature(
        &orig_sig,
        |name| name != "self" && name != "children",
        false,
    )?;
    let param_specs = build_param_specs(parameters.bind(py))?;
    let sig = py
        .import("inspect")?
        .getattr("Signature")?
        .call1((parameters.bind(py),))?;
    let render = user_class.getattr("render")?;
    let render_sig = py
        .import("inspect")?
        .getattr("signature")?
        .call1((&render,))?;
    let pass_children = signature_has_parameter(&render_sig, "children")?;
    let attrs = PyDict::new(py);
    attrs.set_item("_kind", "class")?;
    attrs.set_item("_user_class", user_class)?;
    attrs.set_item("_render_func", render)?;
    attrs.set_item("_sig", sig)?;
    attrs.set_item("_param_specs", param_specs)?;
    attrs.set_item("_positional_args", positional_args)?;
    attrs.set_item("_var_keyword", var_keyword)?;
    attrs.set_item("_pass_children", pass_children)?;
    attrs.set_item("_children_positional_index", py.None())?;
    let name: String = user_class.getattr("__name__")?.extract()?;
    let module: String = user_class.getattr("__module__")?.extract()?;
    make_dynamic_class(py, &name, &module, &attrs)
}

fn make_sig<'py>(func: &Bound<'py, PyAny>) -> PyResult<(Bound<'py, PyAny>, Vec<String>)> {
    let py = func.py();
    let sig = py.import("inspect")?.getattr("signature")?.call1((func,))?;
    let positional_args = positional_args_from_signature(&sig)?;
    Ok((sig, positional_args))
}

fn positional_args_from_signature(sig: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let py = sig.py();
    let parameter_cls = py.import("inspect")?.getattr("Parameter")?;
    let pos_only = parameter_cls.getattr("POSITIONAL_ONLY")?;
    let pos_or_kw = parameter_cls.getattr("POSITIONAL_OR_KEYWORD")?;
    let mut positional = Vec::new();
    let parameters = sig.getattr("parameters")?;
    for item in parameters.call_method0("items")?.try_iter()? {
        let item = item?;
        let pair = item.cast::<PyTuple>()?;
        let name: String = pair.get_item(0)?.extract()?;
        let param = pair.get_item(1)?;
        let kind = param.getattr("kind")?;
        if kind.eq(&pos_only)? || kind.eq(&pos_or_kw)? {
            positional.push(name);
        }
    }
    Ok(positional)
}

fn filter_signature<F>(
    sig: &Bound<'_, PyAny>,
    include: F,
    track_children: bool,
) -> PyResult<(Py<PyAny>, bool, Option<usize>, Option<String>)>
where
    F: Fn(&str) -> bool,
{
    let py = sig.py();
    let parameter_cls = py.import("inspect")?.getattr("Parameter")?;
    let pos_only_kind = parameter_cls.getattr("POSITIONAL_ONLY")?;
    let pos_or_kw_kind = parameter_cls.getattr("POSITIONAL_OR_KEYWORD")?;
    let var_keyword_kind = parameter_cls.getattr("VAR_KEYWORD")?;
    let parameters = PyList::empty(py);
    let mut pass_children = false;
    let mut children_positional_index = None;
    let mut positional_index = 0_usize;
    let mut var_keyword = None;
    let parameters_mapping = sig.getattr("parameters")?;
    for item in parameters_mapping.call_method0("items")?.try_iter()? {
        let item = item?;
        let pair = item.cast::<PyTuple>()?;
        let name: String = pair.get_item(0)?.extract()?;
        let param = pair.get_item(1)?;
        let kind = param.getattr("kind")?;
        let positional = kind.eq(&pos_only_kind)? || kind.eq(&pos_or_kw_kind)?;
        if track_children && name == "children" {
            pass_children = true;
            if positional {
                children_positional_index = Some(positional_index);
            }
        }
        if kind.eq(&var_keyword_kind)? {
            var_keyword = Some(name.clone());
        }
        if include(&name) {
            parameters.append(param)?;
            if positional {
                positional_index += 1;
            }
        }
    }
    Ok((
        parameters.unbind().into_any(),
        pass_children,
        children_positional_index,
        var_keyword,
    ))
}

fn build_param_specs(parameters: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = parameters.py();
    let parameter_cls = py.import("inspect")?.getattr("Parameter")?;
    let pos_only = parameter_cls.getattr("POSITIONAL_ONLY")?;
    let pos_or_kw = parameter_cls.getattr("POSITIONAL_OR_KEYWORD")?;
    let kw_only = parameter_cls.getattr("KEYWORD_ONLY")?;
    let var_kw = parameter_cls.getattr("VAR_KEYWORD")?;
    let empty = parameter_cls.getattr("empty")?;
    let specs = PyList::empty(py);

    for param in parameters.try_iter()? {
        let param = param?;
        let name: String = param.getattr("name")?.extract()?;
        let kind = param.getattr("kind")?;
        let kind_code = if kind.eq(&pos_only)? {
            0_u8
        } else if kind.eq(&pos_or_kw)? {
            1_u8
        } else if kind.eq(&kw_only)? {
            2_u8
        } else if kind.eq(&var_kw)? {
            3_u8
        } else {
            continue;
        };
        let default = param.getattr("default")?;
        let has_default = !default.eq(&empty)?;
        let spec = PyTuple::new(
            py,
            [
                name.into_pyobject(py)?.into_any().unbind(),
                kind_code.into_pyobject(py)?.into_any().unbind(),
                PyBool::new(py, has_default).to_owned().into_any().unbind(),
                default.unbind(),
            ],
        )?;
        specs.append(spec)?;
    }

    Ok(specs.unbind().into_any())
}

fn signature_has_parameter(sig: &Bound<'_, PyAny>, name: &str) -> PyResult<bool> {
    sig.getattr("parameters")?.contains(name)
}
