use super::{Arguments, Binding, Fragment, Input, Op, RenderPlan, HTML};
use crate::component::{class_metadata_for_type, ClassMetadata, ComponentKind, CLASS_CACHE};
use crate::utils::is_python_keyword;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyTuple, PyType};
use std::sync::Arc;

// Bound expansion of nested plans independently of the size of the input data.
const MAX_PLAN_DEPTH: usize = 16;

// Intermediate expressions exist only at decoration time. Consecutive pieces
// of markup, including constant attributes, become one literal in the plan.
enum Expr {
    Module,
    Tag(Arc<ClassMetadata>),
    Open(Arc<ClassMetadata>, Vec<Op>),
    Node(Fragment),
    Sequence(Fragment),
    Component(Arc<RenderPlan>),
    Input(Input),
    Constant(Py<PyAny>),
    Tuple(Vec<Expr>),
    Formatted(usize),
}

fn append(ops: &mut Vec<Op>, op: Op) {
    if let (Some(Op::Literal(last)), Op::Literal(next)) = (ops.last_mut(), &op) {
        last.push_str(next);
    } else {
        ops.push(op);
    }
}

impl Expr {
    fn input(self) -> Option<Input> {
        match self {
            Self::Input(input) => Some(input),
            _ => None,
        }
    }

    fn constant(self) -> Option<Py<PyAny>> {
        match self {
            Self::Constant(c) => Some(c),
            _ => None,
        }
    }

    fn node(self, py: Python<'_>) -> Option<Fragment> {
        match self {
            Self::Open(tag, attrs) => element(py, tag, attrs, vec![]),
            Self::Node(node) => Some(node),
            _ => None,
        }
    }
}

fn element(
    py: Python<'_>,
    tag: Arc<ClassMetadata>,
    attrs: Vec<Op>,
    children: Vec<Expr>,
) -> Option<Fragment> {
    let mut ops = vec![Op::Literal(format!("<{}", tag.name))];
    for attr in attrs {
        append(&mut ops, attr);
    }
    append(&mut ops, Op::Literal(">".into()));
    for child in children {
        match child {
            Expr::Input(input) if !tag.list_only => ops.push(Op::Text(input)),
            Expr::Constant(value) if !tag.list_only => {
                let s = value.bind(py).cast_exact::<PyString>().ok()?.to_str().ok()?;
                append(&mut ops, Op::Literal(crate::escape::escape_str(s)));
            }
            Expr::Sequence(sequence) if !tag.list_only => ops.extend(sequence.ops),
            other => {
                let node = other.node(py)?;
                if tag.list_only && !node.list_item {
                    return None;
                }
                for op in node.ops {
                    append(&mut ops, op);
                }
            }
        }
    }
    append(&mut ops, Op::Literal(format!("</{}>", tag.name)));
    Some(Fragment {
        ops,
        list_item: tag.name.as_ref() == "li",
    })
}

fn attributes(
    py: Python<'_>,
    stack: &mut Vec<Expr>,
    count: usize,
    names: &Bound<'_, PyTuple>,
) -> Option<Expr> {
    if names.len() != count {
        return None;
    }
    let values = stack.split_off(stack.len().checked_sub(count)?);
    let Expr::Tag(tag) = stack.pop()? else { return None };
    let mut attrs = Vec::new();
    for (name, value) in names.iter_borrowed().zip(values) {
        let key = name.cast_exact::<PyString>().ok()?;
        if is_python_keyword(key.to_str().ok()?) {
            return None;
        }
        match value {
            Expr::Constant(value) => {
                let mut buf = String::new();
                super::attribute(&key, value.bind(py).clone(), &mut buf)?;
                append(&mut attrs, Op::Literal(buf));
            }
            Expr::Input(input) => attrs.push(Op::Attribute(key.to_owned().unbind(), input)),
            _ => return None,
        }
    }
    Some(Expr::Open(tag, attrs))
}

fn subscript(py: Python<'_>, base: Expr, index: Expr) -> Option<Expr> {
    let (tag, attrs) = match base {
        Expr::Tag(tag) => (tag, vec![]),
        Expr::Open(tag, attrs) => (tag, attrs),
        Expr::Input(Input::Item) => {
            let key = index.constant()?.bind(py).cast_exact::<PyString>().ok()?.clone();
            return Some(Expr::Input(Input::Field(key.unbind())));
        }
        _ => return None,
    };
    let children = match index {
        Expr::Tuple(children) => children,
        Expr::Sequence(sequence) => vec![Expr::Node(sequence)],
        child => vec![child],
    };
    Some(Expr::Node(element(py, tag, attrs, children)?))
}

fn call(target: Expr, inputs: Arguments) -> Option<Expr> {
    let Expr::Component(plan) = target else { return None };
    if let Arguments::Positional(values) = &inputs {
        if values.len() != plan.params.len() {
            return None;
        }
    }
    Some(Expr::Node(Fragment {
        list_item: plan.body.list_item,
        ops: vec![Op::Call(plan, inputs)],
    }))
}

struct Instruction<'py> {
    name: String,
    arg: usize,
    value: Bound<'py, PyAny>,
}

// Disassemble through the running interpreter, not hardcoded opcode numbers,
// byte offsets, or CPython object layouts. Reject unrecognized bytecode.
fn instructions<'py>(code: &Bound<'py, PyAny>) -> Option<Instructions<'py>> {
    let py = code.py();
    let dis = py.import("dis").ok()?;
    let constants = code.getattr("co_consts").ok()?.cast_into::<PyTuple>().ok()?;
    let instructions = dis.call_method1("get_instructions", (code,)).ok()?;
    let mut result = Vec::new();
    for ins in instructions.try_iter().ok()? {
        let ins = ins.ok()?;
        let mut name: String = ins.getattr(pyo3::intern!(py, "opname")).ok()?.extract().ok()?;
        let arg = ins.getattr(pyo3::intern!(py, "arg")).ok()?
            .extract::<Option<usize>>().ok()?.unwrap_or(0);
        let mut value = ins.getattr(pyo3::intern!(py, "argval")).ok()?;
        match name.as_str() {
            "RESUME" | "PRECALL" => continue,
            "KW_NAMES" => value = constants.get_item(arg).ok()?,
            "BINARY_OP" if ins.getattr("argrepr").ok()?.eq("[]").ok()? => {
                name = "BINARY_SUBSCR".into();
            }
            "LOAD_FAST_LOAD_FAST" | "LOAD_FAST_BORROW_LOAD_FAST_BORROW" => {
                for index in [arg >> 4, arg & 15] {
                    result.push(Instruction {
                        name: "LOAD_FAST".into(),
                        arg: index,
                        value: value.clone(),
                    });
                }
                continue;
            }
            _ => {}
        }
        result.push(Instruction { name, arg, value });
    }
    Some(result.into_iter().peekable())
}

type Instructions<'py> = std::iter::Peekable<std::vec::IntoIter<Instruction<'py>>>;

fn expect<'py>(code: &mut Instructions<'py>, name: &str) -> Option<Instruction<'py>> {
    let op = code.next()?;
    (op.name == name).then_some(op)
}

fn binding<'py>(
    bindings: &mut Vec<Binding>,
    namespace: &Bound<'py, PyDict>,
    name: &Bound<'py, PyAny>,
) -> Option<Bound<'py, PyAny>> {
    let name = name.cast_exact::<PyString>().ok()?;
    let expected = namespace.get_item(name).ok()??;
    if !bindings.iter().any(|b| namespace.is(&b.namespace) && name.is(&b.name)) {
        bindings.push(Binding {
            namespace: namespace.clone().unbind(),
            name: name.clone().unbind(),
            expected: expected.clone().unbind(),
        });
    }
    Some(expected)
}

struct Compiler<'py> {
    globals: Bound<'py, PyDict>,
    argc: usize,
    bindings: Vec<Binding>,
    dependencies: Vec<Arc<RenderPlan>>,
    inlined_loops: usize,
}

pub(super) fn compile(func: &Bound<'_, PyAny>, metadata: &ClassMetadata) -> Option<RenderPlan> {
    let code = func.getattr("__code__").ok()?;
    let argc = metadata.positional_args.len();
    if code.getattr("co_argcount").ok()?.extract::<usize>().ok()? != argc
        || code.getattr("co_kwonlyargcount").ok()?.extract::<usize>().ok()? != 0
        || code.getattr("co_names").ok()?.len().ok()? == 0
        || !func.getattr("__closure__").ok()?.is_none()
        || func.hasattr("__wrapped__").ok()?
        || func.hasattr("__signature__").ok()?
    {
        return None;
    }
    let mut compiler = Compiler {
        globals: func.getattr("__globals__").ok()?.cast_into_exact::<PyDict>().ok()?,
        argc,
        bindings: Vec::new(),
        dependencies: Vec::new(),
        inlined_loops: 0,
    };
    let mut stream = instructions(&code)?;
    let body = compiler.expression(&mut stream, None)?;
    // Only the comprehension's exception cleanup may follow the return.
    for _ in 0..compiler.inlined_loops {
        for name in ["SWAP", "POP_TOP", "SWAP", "STORE_FAST", "RERAISE"] {
            expect(&mut stream, name)?;
        }
    }
    let depth = 1 + compiler.dependencies.iter().map(|plan| plan.depth).max().unwrap_or(0);
    if stream.next().is_some() || depth > MAX_PLAN_DEPTH {
        return None;
    }
    Some(RenderPlan {
        func: func.clone().unbind(),
        code: code.unbind(),
        bindings: compiler.bindings,
        dependencies: compiler.dependencies,
        depth,
        params: metadata.positional_py_args.clone(),
        body,
    })
}

impl<'py> Compiler<'py> {
    fn global(&mut self, name: &Bound<'py, PyAny>) -> Option<Expr> {
        let global = binding(&mut self.bindings, &self.globals, name)?;
        if global.is(&HTML.get(global.py())?.0) {
            return Some(Expr::Module);
        }
        let ptr = global.as_ptr() as usize;
        let plan = CLASS_CACHE.with(|cache| cache.borrow().get(&ptr)?.plan.clone())?;
        if !self.dependencies.iter().any(|dep| Arc::ptr_eq(dep, &plan)) {
            self.dependencies.push(plan.clone());
        }
        Some(Expr::Component(plan))
    }

    fn tag(&mut self, name: &Bound<'py, PyAny>) -> Option<Expr> {
        let py = name.py();
        let (html, exports) = HTML.get(py)?;
        let class = binding(&mut self.bindings, &html.bind(py).dict(), name)?;
        if !class.is(exports.bind(py).get_item(name).ok()??) {
            return None;
        }
        let tag = class_metadata_for_type(class.cast::<PyType>().ok()?).ok()?;
        if tag.kind != ComponentKind::Element || tag.attributes.is_some() {
            return None;
        }
        Some(Expr::Tag(tag))
    }

    fn expression(
        &mut self,
        stream: &mut Instructions<'py>,
        local: Option<usize>,
    ) -> Option<Fragment> {
        let py = self.globals.py();
        let mut stack = Vec::new();
        loop {
            let ins = stream.next()?;
            let arg = ins.arg;
            let expr = match ins.name.as_str() {
                "LOAD_GLOBAL" => self.global(&ins.value)?,
                "LOAD_ATTR" | "LOAD_METHOD" => {
                    let Expr::Module = stack.pop()? else { return None };
                    self.tag(&ins.value)?
                }
                "LOAD_FAST" | "LOAD_FAST_BORROW" => {
                    if local == Some(arg) {
                        Expr::Input(Input::Item)
                    } else if arg < self.argc {
                        Expr::Input(Input::Arg(arg))
                    } else {
                        return None;
                    }
                }
                "LOAD_CONST" => Expr::Constant(ins.value.unbind()),
                "FORMAT_SIMPLE" | "FORMAT_VALUE" if arg == 0 => {
                    let Input::Arg(index) = stack.pop()?.input()? else { return None };
                    Expr::Formatted(index)
                }
                "BUILD_STRING" if arg == 2 => {
                    let Expr::Formatted(index) = stack.pop()? else { return None };
                    let prefix = stack.pop()?.constant()?.bind(py).extract::<String>().ok()?;
                    Expr::Input(Input::Prefixed(prefix, index))
                }
                "CALL_FUNCTION_KW" | "CALL_KW" => {
                    let keys = stack.pop()?.constant()?;
                    attributes(py, &mut stack, arg, keys.bind(py).cast::<PyTuple>().ok()?)?
                }
                "KW_NAMES" => {
                    let count = expect(stream, "CALL")?.arg;
                    attributes(py, &mut stack, count, ins.value.cast::<PyTuple>().ok()?)?
                }
                "CALL" | "CALL_FUNCTION" => {
                    let args = stack.split_off(stack.len().checked_sub(arg)?);
                    let inputs = args.into_iter().map(Expr::input).collect::<Option<_>>()?;
                    call(stack.pop()?, Arguments::Positional(inputs))?
                }
                "BUILD_TUPLE" => Expr::Tuple(stack.split_off(stack.len().checked_sub(arg)?)),
                "BINARY_SUBSCR" => {
                    let index = stack.pop()?;
                    subscript(py, stack.pop()?, index)?
                }
                "GET_ITER" if local.is_none() => {
                    let Input::Arg(index) = stack.pop()?.input()? else { return None };
                    self.inline_loop(stream, index)?
                }
                "MAKE_FUNCTION" if arg == 0 && local.is_none() => {
                    let mut code = stack.pop()?.constant()?;
                    if code.bind(py).is_exact_instance_of::<PyString>() {
                        // Python 3.10 also pushes the comprehension's qualified name.
                        code = stack.pop()?.constant()?;
                    }
                    self.separate_loop(stream, code.bind(py))?
                }
                "BUILD_MAP" if arg == 0 && local.is_some() => {
                    // A call with no positional arguments and exactly **item.
                    let args = stack.pop()?.constant()?;
                    if !args.bind(py).cast::<PyTuple>().ok()?.is_empty() {
                        return None;
                    }
                    let load = stream.next()?;
                    if !matches!(load.name.as_str(), "LOAD_FAST" | "LOAD_FAST_BORROW")
                        || Some(load.arg) != local
                        || expect(stream, "DICT_MERGE")?.arg != 1
                    {
                        return None;
                    }
                    expect(stream, "CALL_FUNCTION_EX")?;
                    call(stack.pop()?, Arguments::ItemKeywords)?
                }
                "LIST_APPEND" if local.is_some() && arg == 2 => break,
                "RETURN_VALUE" if local.is_none() => break,
                _ => return None,
            };
            stack.push(expr);
        }
        if stack.len() != 1 {
            return None;
        }
        stack.pop()?.node(py)
    }

    // Python 3.12+ (PEP 709). Only one unfiltered loop over a parameter,
    // without assignments outside the comprehension's own local.
    fn inline_loop(&mut self, stream: &mut Instructions<'py>, index: usize) -> Option<Expr> {
        let local = expect(stream, "LOAD_FAST_AND_CLEAR")?.arg;
        if local < self.argc
            || expect(stream, "SWAP")?.arg != 2
            || expect(stream, "BUILD_LIST")?.arg != 0
            || expect(stream, "SWAP")?.arg != 2
        {
            return None;
        }
        stream.next_if(|i| i.name == "GET_ITER");
        let sequence = self.loop_body(stream, index, local)?;
        expect(stream, "JUMP_BACKWARD")?;
        expect(stream, "END_FOR")?;
        stream.next_if(|i| matches!(i.name.as_str(), "POP_ITER" | "POP_TOP"));
        if expect(stream, "SWAP")?.arg != 2 || expect(stream, "STORE_FAST")?.arg != local {
            return None;
        }
        self.inlined_loops += 1;
        Some(sequence)
    }

    // In 3.10 and 3.11 the same expression lives in a separate code object.
    fn separate_loop(
        &mut self,
        stream: &mut Instructions<'py>,
        code: &Bound<'py, PyAny>,
    ) -> Option<Expr> {
        if !code.getattr("co_name").ok()?.eq("<listcomp>").ok()? {
            return None;
        }
        let index = expect(stream, "LOAD_FAST")?.arg;
        expect(stream, "GET_ITER")?;
        let invoke = stream.next()?;
        if index >= self.argc
            || !matches!((invoke.name.as_str(), invoke.arg), ("CALL", 0) | ("CALL_FUNCTION", 1))
        {
            return None;
        }
        let mut nested = instructions(code)?;
        if expect(&mut nested, "BUILD_LIST")?.arg != 0 || expect(&mut nested, "LOAD_FAST")?.arg != 0 {
            return None;
        }
        let sequence = self.loop_body(&mut nested, index, 1)?;
        if !matches!(nested.next()?.name.as_str(), "JUMP_BACKWARD" | "JUMP_ABSOLUTE") {
            return None;
        }
        expect(&mut nested, "RETURN_VALUE")?;
        nested.next().is_none().then_some(sequence)
    }

    fn loop_body(
        &mut self,
        stream: &mut Instructions<'py>,
        index: usize,
        local: usize,
    ) -> Option<Expr> {
        expect(stream, "FOR_ITER")?;
        if expect(stream, "STORE_FAST")?.arg != local {
            return None;
        }
        let body = self.expression(stream, Some(local))?;
        Some(Expr::Sequence(Fragment {
            ops: vec![Op::Each(index, body.ops)],
            list_item: body.list_item,
        }))
    }
}
