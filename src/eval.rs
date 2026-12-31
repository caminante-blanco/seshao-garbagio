use crate::ast::{Document, Expr, Node, TableRow, Value};
use crate::parser::parse_document;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;

const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct EvalError {
    pub message: String,
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "eval error: {}", self.message)
    }
}

impl std::error::Error for EvalError {}

fn err(msg: impl Into<String>) -> EvalError {
    EvalError {
        message: msg.into(),
    }
}

#[derive(Debug, Clone)]
struct MacroDef {
    name: String,
    params: Vec<String>,
    /// Optional trailing `:rest <name>` parameter capturing 0..N extra args as thunks.
    rest_param: Option<String>,
    pre_eval: Vec<Expr>,
    body: Expr,
    /// Snapshot of the environment *before* this macro was bound (outer-scope-until-done).
    def_env: Env,
}

#[derive(Debug, Clone)]
struct Thunk {
    expr: Expr,
    env: Env,
}

/// An argument passed to a form/macro call, either written locally in the current scope
/// or spliced hygienically from a caller's `:rest` parameter.
#[derive(Debug, Clone)]
enum CallArg<'a> {
    Local(&'a Expr),
    Spliced(Thunk),
}

#[derive(Debug, Clone, Default)]
pub struct Env {
    macros: HashMap<String, Arc<MacroDef>>,
    params: HashMap<String, Arc<Thunk>>,
    rest_params: HashMap<String, Arc<Vec<Thunk>>>,
    /// Dynamically scoped value slots bound via `(* :name value)`.
    dynamics: HashMap<String, Value>,
}

impl Env {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return sorted names of all 1-argument macros currently visible in this scope.
    pub fn one_arg_macros(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .macros
            .iter()
            .filter(|(_, def)| def.params.len() == 1)
            .map(|(k, _)| k.clone())
            .collect();
        names.sort();
        names
    }

    fn clear_macros(&mut self) {
        self.macros.clear();
    }

    fn define_macro(&mut self, mut def: MacroDef) {
        // Outer-scope-until-done: capture snapshot before inserting `def.name`.
        def.def_env = self.clone();
        let name = def.name.clone();
        self.macros.insert(name, Arc::new(def));
    }

    /// Merge `other`'s macros on top of `self`.
    fn merge_macros(&mut self, other: &Env) {
        for (k, v) in &other.macros {
            self.macros.insert(k.clone(), Arc::clone(v));
        }
    }
}

enum EvalResult {
    Nodes(Vec<Node>),
    Val(Value),
    /// Metadata extracted from `(metadata ...)`.
    Metadata(BTreeMap<String, Value>),
    /// Side-effect only (`def`, `*` bind, `clear-namespace`).
    Empty,
}

/// Load all `.seshao` dotfiles from `content_root` down to `doc_path`'s parent directory.
pub fn load_upstream_env(content_root: &Path, doc_path: &Path) -> Result<Env, String> {
    let mut env = Env::new();
    let parent = match doc_path.parent() {
        Some(p) => p,
        None => return Ok(env),
    };
    let rel = match parent.strip_prefix(content_root) {
        Ok(r) => r,
        Err(_) => return Ok(env),
    };

    let mut dirs = vec![content_root.to_path_buf()];
    let mut cur = content_root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        dirs.push(cur.clone());
    }

    for dir in dirs {
        let defs_path = dir.join(".seshao");
        if defs_path.is_file() {
            let src = fs::read_to_string(&defs_path)
                .map_err(|e| format!("failed to read {}: {e}", defs_path.display()))?;
            let exprs = parse_document(&src)
                .map_err(|e| format!("in {}: {e}", defs_path.display()))?;
            for expr in &exprs {
                match expr {
                    Expr::List(items) if matches!(head_name(items), Some("def")) => {
                        register_def(items, &mut env)
                            .map_err(|e| format!("in {}: {e}", defs_path.display()))?;
                    }
                    Expr::List(items) if matches!(head_name(items), Some("clear-namespace")) => {
                        apply_clear_namespace(&items[1..], &mut env)
                            .map_err(|e| format!("in {}: {e}", defs_path.display()))?;
                    }
                    Expr::List(items) if matches!(head_name(items), Some("*")) => {
                        let _ = eval_dynamic(&items[1..], &mut env, 0)
                            .map_err(|e| format!("in {}: {e}", defs_path.display()))?;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(env)
}

pub fn eval_document_str(src: &str, base_env: Env) -> Result<Document, String> {
    eval_document_str_with(src, base_env, None)
}

pub fn eval_document_str_with(
    src: &str,
    base_env: Env,
    wrapper: Option<&str>,
) -> Result<Document, String> {
    let exprs = parse_document(src).map_err(|e| e.to_string())?;
    eval_document_with(&exprs, base_env, wrapper).map_err(|e| e.to_string())
}

pub fn eval_document(exprs: &[Expr], env: Env) -> Result<Document, EvalError> {
    eval_document_with(exprs, env, None)
}

fn extract_root_color(env: &Env, name: &str) -> Option<String> {
    let val = env.dynamics.get(name)?;
    let raw = val.as_str_lossy();
    let clean = raw.strip_prefix('#').unwrap_or(&raw).trim().to_string();
    if clean.is_empty() { None } else { Some(clean) }
}

fn extract_root_value(env: &Env, name: &str) -> Option<String> {
    let val = env.dynamics.get(name)?;
    let clean = val.as_str_lossy().trim().to_string();
    if clean.is_empty() { None } else { Some(clean) }
}

pub fn eval_document_with(
    exprs: &[Expr],
    mut env: Env,
    wrapper: Option<&str>,
) -> Result<Document, EvalError> {
    let mut metadata = BTreeMap::new();
    let mut body = Vec::new();

    if let Some(wname) = wrapper {
        let clean = strip_colon(wname);
        // Keep top-level definitions and `(metadata ...)` intact while wrapping the
        // document's body expressions in `(wname <body...>)` so style wrappers like
        // `(font-size ...)` do not swallow document metadata.
        let mut content_exprs = Vec::new();
        for expr in exprs {
            if let Expr::List(items) = expr
                && matches!(head_name(items), Some("def" | "clear-namespace" | "*"))
            {
                let _ = eval_expr(expr, &mut env, 0)?;
            } else if let Expr::List(items) = expr
                && matches!(head_name(items), Some("metadata"))
            {
                if let EvalResult::Metadata(m) = eval_expr(expr, &mut env, 0)? {
                    metadata.extend(m);
                }
            } else {
                content_exprs.push(expr.clone());
            }
        }
        let mac = env
            .macros
            .get(clean)
            .cloned()
            .ok_or_else(|| err(format!("unknown :-with wrapper ':{clean}'")))?;
        if mac.params.len() != 1 {
            return Err(err(format!(
                "macro ':{clean}' expects {} argument(s), got 1",
                mac.params.len()
            )));
        }

        // Run the wrapper's pre-eval so `(* :background)` / `(* :foreground)` bound by a
        // `:-with` theme wrapper become the document's page colors directly.
        let mut body_env = env.clone();
        body_env.merge_macros(&mac.def_env);
        for pre in &mac.pre_eval {
            if let Expr::List(items) = pre {
                match head_name(items) {
                    Some("def") => register_def(items, &mut body_env)?,
                    Some("clear-namespace") => apply_clear_namespace(&items[1..], &mut body_env)?,
                    Some("*") => {
                        let _ = eval_dynamic(&items[1..], &mut body_env, 1)?;
                    }
                    _ => {
                        let _ = eval_expr(pre, &mut body_env, 1)?;
                    }
                }
            }
        }

        let page_background = extract_root_color(&body_env, "background");
        let page_foreground = extract_root_color(&body_env, "foreground");
        let page_font = extract_root_value(&body_env, "font");
        let page_font_size = extract_root_value(&body_env, "font-size");

        if !content_exprs.is_empty() {
            let arg = if content_exprs.len() == 1 {
                content_exprs.into_iter().next().unwrap()
            } else {
                Expr::List(content_exprs)
            };
            let mut mac_exec_env = mac.def_env.clone();
            mac_exec_env.dynamics = body_env.dynamics.clone();
            let param = &mac.params[0];
            if param != "_" {
                mac_exec_env.params.insert(
                    param.clone(),
                    Arc::new(Thunk {
                        expr: arg,
                        env: body_env,
                    }),
                );
            }
            match eval_expr(&mac.body, &mut mac_exec_env, 1)? {
                EvalResult::Metadata(m) => metadata.extend(m),
                EvalResult::Nodes(ns) => body.extend(ns),
                EvalResult::Val(v) => body.push(Node::Text(v.as_str_lossy())),
                EvalResult::Empty => {}
            }
        }
        return Ok(Document {
            metadata,
            page_background,
            page_foreground,
            page_font,
            page_font_size,
            body,
        });
    }

    for expr in exprs {
        match eval_expr(expr, &mut env, 0)? {
            EvalResult::Metadata(m) => metadata.extend(m),
            EvalResult::Nodes(ns) => body.extend(ns),
            EvalResult::Val(v) => body.push(Node::Text(v.as_str_lossy())),
            EvalResult::Empty => {}
        }
    }

    let page_background = extract_root_color(&env, "background");
    let page_foreground = extract_root_color(&env, "foreground");
    let page_font = extract_root_value(&env, "font");
    let page_font_size = extract_root_value(&env, "font-size");

    Ok(Document {
        metadata,
        page_background,
        page_foreground,
        page_font,
        page_font_size,
        body,
    })
}

fn head_name(items: &[Expr]) -> Option<&str> {
    match items.first()? {
        Expr::Atom(s) | Expr::Sym(s) => Some(s.as_str()),
        _ => None,
    }
}

fn strip_colon(name: &str) -> &str {
    name.strip_prefix(':').unwrap_or(name)
}

fn apply_clear_namespace(args: &[Expr], env: &mut Env) -> Result<(), EvalError> {
    if args.is_empty() {
        env.clear_macros();
        return Ok(());
    }
    for arg in args {
        match arg {
            Expr::Sym(s) => {
                env.macros.remove(strip_colon(s));
            }
            other => {
                return Err(err(format!(
                    "clear-namespace expects ':'-prefixed symbol argument(s), got {other:?}"
                )));
            }
        }
    }
    Ok(())
}

fn register_def(items: &[Expr], env: &mut Env) -> Result<(), EvalError> {
    // Canonical 4-element form: (def :name (params...) (pre-eval...) (body))
    if items.len() != 5 {
        return Err(err(format!(
            "def requires 4 arguments (:name, params, pre-eval, body), got {}",
            items.len().saturating_sub(1)
        )));
    }

    let name = match &items[1] {
        Expr::Sym(s) => strip_colon(s).to_string(),
        other => {
            return Err(err(format!(
                "def name must be a ':'-prefixed symbol, got {other:?}"
            )));
        }
    };

    let (params, rest_param) = match &items[2] {
        Expr::List(list) => {
            let mut out = Vec::with_capacity(list.len());
            let mut rest_param = None;
            let mut i = 0;
            while i < list.len() {
                match &list[i] {
                    Expr::Sym(s) => {
                        let name = strip_colon(s);
                        if name == "rest" {
                            let Some(next) = list.get(i + 1) else {
                                return Err(err(":rest requires a trailing parameter name"));
                            };
                            let rest_name = match next {
                                Expr::Sym(ns) => strip_colon(ns).to_string(),
                                other => {
                                    return Err(err(format!(
                                        ":rest parameter must be a ':'-prefixed symbol, got {other:?}"
                                    )));
                                }
                            };
                            if i + 2 != list.len() {
                                return Err(err(":rest parameter must be the last parameter"));
                            }
                            rest_param = Some(rest_name);
                            break;
                        }
                        out.push(name.to_string());
                        i += 1;
                    }
                    other => {
                        return Err(err(format!(
                            "def parameter must be a ':'-prefixed symbol, got {other:?}"
                        )));
                    }
                }
            }
            (out, rest_param)
        }
        other => return Err(err(format!("def params must be a list, got {other:?}"))),
    };

    let pre_eval = match &items[3] {
        Expr::List(list) => list.clone(),
        other => {
            return Err(err(format!(
                "def pre-eval must be a list, got {other:?}"
            )));
        }
    };

    let body = items[4].clone();
    env.define_macro(MacroDef {
        name,
        params,
        rest_param,
        pre_eval,
        body,
        def_env: Env::new(), // replaced inside define_macro
    });
    Ok(())
}

fn eval_dynamic(args: &[Expr], env: &mut Env, depth: usize) -> Result<EvalResult, EvalError> {
    match args {
        [name_expr] => {
            let name = match name_expr {
                Expr::Sym(s) => strip_colon(s),
                other => {
                    return Err(err(format!(
                        "'(* :name)' expects a ':'-prefixed symbol, got {other:?}"
                    )));
                }
            };
            let val = env
                .dynamics
                .get(name)
                .cloned()
                .ok_or_else(|| err(format!("unbound dynamic value ':{name}'")))?;
            Ok(EvalResult::Val(val))
        }
        [name_expr, val_expr] => {
            let name = match name_expr {
                Expr::Sym(s) => strip_colon(s).to_string(),
                other => {
                    return Err(err(format!(
                        "'(* :name val)' expects a ':'-prefixed symbol, got {other:?}"
                    )));
                }
            };
            let val = eval_value(val_expr, env, depth + 1)?;
            env.dynamics.insert(name, val);
            Ok(EvalResult::Empty)
        }
        _ => Err(err("'*' expects 1 argument (read) or 2 arguments (bind)")),
    }
}

fn eval_expr(expr: &Expr, env: &mut Env, depth: usize) -> Result<EvalResult, EvalError> {
    if depth > MAX_DEPTH {
        return Err(err("maximum macro expansion depth exceeded"));
    }

    match expr {
        Expr::Str(s) => Ok(EvalResult::Nodes(vec![Node::Text(s.clone())])),
        Expr::Sym(s) => eval_sym(s, env, depth),
        Expr::Atom(a) => Ok(EvalResult::Val(Value::Sym(a.clone()))),
        Expr::Key(k) => Err(err(format!("unexpected key ':-{k}' outside key-value position"))),
        Expr::List(items) => {
            if items.is_empty() {
                return Ok(EvalResult::Empty);
            }
            // Grouping sequence: `((form1 ...) (form2 ...))`
            if matches!(items[0], Expr::List(_)) {
                let mut local_env = env.clone();
                let mut nodes = Vec::new();
                for arg in expand_call_args(items, env) {
                    match eval_call_arg(&arg, &mut local_env, depth + 1)? {
                        EvalResult::Nodes(ns) => nodes.extend(ns),
                        EvalResult::Val(v) => nodes.push(Node::Text(v.as_str_lossy())),
                        EvalResult::Metadata(_) | EvalResult::Empty => {}
                    }
                }
                return Ok(EvalResult::Nodes(nodes));
            }

            let name = head_name(items)
                .ok_or_else(|| err(format!("invalid form head: {:?}", items[0])))?;
            let args = &items[1..];

            // Calling a parameter thunk as `(param)`.
            if name == "_" {
                return Err(err("cannot reference wildcard parameter ':_'"));
            }
            if let Some(thunk) = env.params.get(name).cloned() {
                let mut t_env = thunk.env.clone();
                return eval_expr(&thunk.expr, &mut t_env, depth + 1);
            }
            if let Some(rest) = env.rest_params.get(name).cloned() {
                return eval_rest_nodes(&rest, depth + 1);
            }

            let expanded = expand_call_args(args, env);

            // User-defined macro invocation.
            if let Some(mac) = env.macros.get(name).cloned() {
                return eval_macro(&mac, &expanded, env, depth + 1);
            }

            eval_builtin(name, items, args, &expanded, env, depth)
        }
    }
}

fn expand_call_args<'a>(args: &'a [Expr], env: &Env) -> Vec<CallArg<'a>> {
    let mut out = Vec::with_capacity(args.len());
    for expr in args {
        if let Expr::Sym(s) = expr
            && let Some(rest) = env.rest_params.get(strip_colon(s))
        {
            for thunk in rest.iter() {
                out.push(CallArg::Spliced(thunk.clone()));
            }
            continue;
        }
        out.push(CallArg::Local(expr));
    }
    out
}

fn eval_call_arg(
    arg: &CallArg<'_>,
    local_env: &mut Env,
    depth: usize,
) -> Result<EvalResult, EvalError> {
    match arg {
        CallArg::Local(expr) => eval_expr(expr, local_env, depth),
        CallArg::Spliced(thunk) => {
            let mut t_env = thunk.env.clone();
            eval_expr(&thunk.expr, &mut t_env, depth)
        }
    }
}

fn eval_value_arg(
    arg: &CallArg<'_>,
    local_env: &mut Env,
    depth: usize,
) -> Result<Value, EvalError> {
    match arg {
        CallArg::Local(expr) => eval_value(expr, local_env, depth),
        CallArg::Spliced(thunk) => {
            let mut t_env = thunk.env.clone();
            eval_value(&thunk.expr, &mut t_env, depth)
        }
    }
}

fn eval_rest_nodes(rest: &[Thunk], depth: usize) -> Result<EvalResult, EvalError> {
    let mut nodes = Vec::new();
    for thunk in rest {
        let mut t_env = thunk.env.clone();
        match eval_expr(&thunk.expr, &mut t_env, depth)? {
            EvalResult::Nodes(ns) => nodes.extend(ns),
            EvalResult::Val(v) => nodes.push(Node::Text(v.as_str_lossy())),
            EvalResult::Metadata(_) | EvalResult::Empty => {}
        }
    }
    Ok(EvalResult::Nodes(nodes))
}

fn eval_sym(name: &str, env: &Env, depth: usize) -> Result<EvalResult, EvalError> {
    if name == "_" {
        return Err(err("cannot reference wildcard parameter ':_'"));
    }
    if let Some(thunk) = env.params.get(name).cloned() {
        let mut t_env = thunk.env.clone();
        return eval_expr(&thunk.expr, &mut t_env, depth + 1);
    }
    if let Some(rest) = env.rest_params.get(name).cloned() {
        return eval_rest_nodes(&rest, depth + 1);
    }
    match name {
        "true" => Ok(EvalResult::Val(Value::Bool(true))),
        "false" => Ok(EvalResult::Val(Value::Bool(false))),
        "newline" => Ok(EvalResult::Nodes(vec![Node::Text("\n".to_string())])),
        other => Ok(EvalResult::Val(Value::Sym(other.to_string()))),
    }
}

fn eval_macro(
    mac: &MacroDef,
    args: &[CallArg<'_>],
    caller_env: &Env,
    depth: usize,
) -> Result<EvalResult, EvalError> {
    if mac.rest_param.is_some() {
        if args.len() < mac.params.len() {
            return Err(err(format!(
                "macro ':{}' expects at least {} argument(s), got {}",
                mac.name,
                mac.params.len(),
                args.len()
            )));
        }
    } else if args.len() != mac.params.len() {
        return Err(err(format!(
            "macro ':{}' expects {} argument(s), got {}",
            mac.name,
            mac.params.len(),
            args.len()
        )));
    }

    // `body_env` runs pre-eval definitions on top of the caller's environment so theme
    // overrides apply to the lazily-evaluated argument ASTs.
    let mut body_env = caller_env.clone();
    body_env.merge_macros(&mac.def_env);
    for pre in &mac.pre_eval {
        if let Expr::List(items) = pre {
            match head_name(items) {
                Some("def") => register_def(items, &mut body_env)?,
                Some("clear-namespace") => apply_clear_namespace(&items[1..], &mut body_env)?,
                Some("*") => {
                    let _ = eval_dynamic(&items[1..], &mut body_env, depth + 1)?;
                }
                _ => {
                    let _ = eval_expr(pre, &mut body_env, depth + 1)?;
                }
            }
        }
    }

    // `mac_exec_env` evaluates the macro's own body using lexical `def_env` for macros
    // (outer-scope-until-done, preventing self-recursion and accidental capture), while
    // dynamic value slots (`(* :name)`) flow dynamically from `body_env` (like Common Lisp
    // special variables).
    let mut mac_exec_env = mac.def_env.clone();
    mac_exec_env.dynamics = body_env.dynamics.clone();
    for (param, arg) in mac.params.iter().zip(args.iter()) {
        if param == "_" {
            continue;
        }
        let thunk = match arg {
            CallArg::Local(expr) => Thunk {
                expr: (*expr).clone(),
                env: body_env.clone(),
            },
            CallArg::Spliced(t) => {
                let mut t = t.clone();
                t.env.dynamics = body_env.dynamics.clone();
                t
            }
        };
        mac_exec_env.rest_params.remove(param);
        mac_exec_env.params.insert(param.clone(), Arc::new(thunk));
    }
    if let Some(rest_name) = &mac.rest_param
        && rest_name != "_"
    {
        let mut thunks = Vec::with_capacity(args.len().saturating_sub(mac.params.len()));
        for arg in &args[mac.params.len()..] {
            let thunk = match arg {
                CallArg::Local(expr) => Thunk {
                    expr: (*expr).clone(),
                    env: body_env.clone(),
                },
                CallArg::Spliced(t) => {
                    let mut t = t.clone();
                    t.env.dynamics = body_env.dynamics.clone();
                    t
                }
            };
            thunks.push(thunk);
        }
        mac_exec_env.params.remove(rest_name);
        mac_exec_env
            .rest_params
            .insert(rest_name.clone(), Arc::new(thunks));
    }

    eval_expr(&mac.body, &mut mac_exec_env, depth + 1)
}

fn eval_value(expr: &Expr, env: &mut Env, depth: usize) -> Result<Value, EvalError> {
    match expr {
        Expr::Str(s) => Ok(Value::Str(s.clone())),
        Expr::Atom(a) => Ok(Value::Sym(a.clone())),
        Expr::Sym(s) => eval_value_from_result(eval_sym(s, env, depth)?),
        Expr::List(_) => eval_value_from_result(eval_expr(expr, env, depth)?),
        Expr::Key(k) => Err(err(format!("unexpected key ':-{k}' as value"))),
    }
}

fn eval_value_from_result(res: EvalResult) -> Result<Value, EvalError> {
    match res {
        EvalResult::Val(v) => Ok(v),
        EvalResult::Nodes(ns) => {
            let mut s = String::new();
            for n in ns {
                if let Node::Text(t) = n {
                    s.push_str(&t);
                }
            }
            Ok(Value::Str(s))
        }
        EvalResult::Metadata(_) | EvalResult::Empty => Ok(Value::Str(String::new())),
    }
}

fn eval_children_args(
    args: &[CallArg<'_>],
    env: &Env,
    depth: usize,
) -> Result<Vec<Node>, EvalError> {
    let mut local_env = env.clone();
    let mut nodes = Vec::new();
    for arg in args {
        match eval_call_arg(arg, &mut local_env, depth + 1)? {
            EvalResult::Nodes(ns) => nodes.extend(ns),
            EvalResult::Val(v) => nodes.push(Node::Text(v.as_str_lossy())),
            EvalResult::Metadata(_) | EvalResult::Empty => {}
        }
    }
    Ok(nodes)
}

fn eval_children(exprs: &[Expr], env: &Env, depth: usize) -> Result<Vec<Node>, EvalError> {
    let expanded = expand_call_args(exprs, env);
    eval_children_args(&expanded, env, depth)
}

fn split_attrs_and_rest_args<'a>(
    args: &[CallArg<'a>],
    env: &mut Env,
    depth: usize,
) -> Result<(BTreeMap<String, Value>, Vec<CallArg<'a>>), EvalError> {
    let mut attrs = BTreeMap::new();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let key_opt = match &args[i] {
            CallArg::Local(Expr::Key(k)) => Some(k.clone()),
            CallArg::Spliced(t) => match &t.expr {
                Expr::Key(k) => Some(k.clone()),
                _ => None,
            },
            _ => None,
        };
        if let Some(k) = key_opt {
            let val_arg = args
                .get(i + 1)
                .ok_or_else(|| err(format!("key ':-{k}' is missing a value")))?;
            let val = eval_value_arg(val_arg, env, depth + 1)?;
            attrs.insert(k, val);
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    Ok((attrs, rest))
}

fn eval_builtin<'a>(
    name: &str,
    full_items: &'a [Expr],
    _raw_args: &'a [Expr],
    args: &[CallArg<'a>],
    env: &mut Env,
    depth: usize,
) -> Result<EvalResult, EvalError> {
    match name {
        "def" => {
            register_def(full_items, env)?;
            Ok(EvalResult::Empty)
        }
        "*" => {
            let exprs: Vec<Expr> = args
                .iter()
                .map(|a| match a {
                    CallArg::Local(e) => (*e).clone(),
                    CallArg::Spliced(t) => t.expr.clone(),
                })
                .collect();
            eval_dynamic(&exprs, env, depth)
        }
        "clear-namespace" => {
            let exprs: Vec<Expr> = args
                .iter()
                .map(|a| match a {
                    CallArg::Local(e) => (*e).clone(),
                    CallArg::Spliced(t) => t.expr.clone(),
                })
                .collect();
            apply_clear_namespace(&exprs, env)?;
            Ok(EvalResult::Empty)
        }
        "+" => {
            let raw = args
                .first()
                .ok_or_else(|| err("'(+ ...)' requires a number argument"))?;
            let v = eval_value_arg(raw, env, depth + 1)?;
            Ok(EvalResult::Val(Value::Number(v.as_str_lossy())))
        }
        "#" => {
            let raw = args
                .first()
                .ok_or_else(|| err("'(# ...)' requires a hex color argument"))?;
            let v = eval_value_arg(raw, env, depth + 1)?;
            let hex = v.as_str_lossy();
            let clean = hex.strip_prefix('#').unwrap_or(&hex).to_string();
            Ok(EvalResult::Val(Value::Color(clean)))
        }
        "=" => {
            let raw = args
                .first()
                .ok_or_else(|| err("'(= ...)' requires a date argument"))?;
            let v = eval_value_arg(raw, env, depth + 1)?;
            Ok(EvalResult::Val(Value::Date(v.as_str_lossy())))
        }
        "metadata" => {
            let (attrs, _) = split_attrs_and_rest_args(args, env, depth)?;
            Ok(EvalResult::Metadata(attrs))
        }
        "section" => {
            let (attrs, rest) = split_attrs_and_rest_args(args, env, depth)?;
            let id = attrs.get("id").map(Value::as_str_lossy);
            let children = eval_children_args(&rest, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Section { id, children }]))
        }
        "heading" => {
            let first = args
                .first()
                .ok_or_else(|| err("heading requires a level argument"))?;
            let level = eval_value_arg(first, env, depth + 1)?
                .as_u8_level()
                .unwrap_or(1)
                .clamp(1, 6);
            let children = eval_children_args(&args[1..], env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Heading { level, children }]))
        }
        "text" => {
            let children = eval_children_args(args, env, depth)?;
            if children.len() == 1 && matches!(children[0], Node::Text(_)) {
                Ok(EvalResult::Nodes(children))
            } else {
                Ok(EvalResult::Nodes(children))
            }
        }
        "quote" => {
            let children = eval_children_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Quote(children)]))
        }
        "line" => Ok(EvalResult::Nodes(vec![Node::Line])),
        "italic" => {
            let children = eval_children_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Italic(children)]))
        }
        "bold" => {
            let children = eval_children_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Bold(children)]))
        }
        "strikethrough" => {
            let children = eval_children_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Strikethrough(children)]))
        }
        "literal" => {
            let children = eval_children_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Literal(children)]))
        }
        "literal-block" => {
            let (attrs, rest) = split_attrs_and_rest_args(args, env, depth)?;
            let lang = attrs
                .get("lang")
                .or_else(|| attrs.get("alt"))
                .map(Value::as_str_lossy);
            let nodes = eval_children_args(&rest, env, depth)?;
            let mut content = String::new();
            for n in nodes {
                collect_plain_text(&n, &mut content);
            }
            Ok(EvalResult::Nodes(vec![Node::LiteralBlock {
                lang,
                content,
            }]))
        }
        "foreground" => {
            let first = args
                .first()
                .ok_or_else(|| err("foreground requires a (# hex) argument"))?;
            let val = eval_value_arg(first, env, depth + 1)?;
            let hex = match val {
                Value::Color(c) => c,
                other => other
                    .as_str_lossy()
                    .trim_start_matches('#')
                    .to_string(),
            };
            let children = eval_children_args(&args[1..], env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Foreground { hex, children }]))
        }
        "background" => {
            let first = args
                .first()
                .ok_or_else(|| err("background requires a (# hex) argument"))?;
            let val = eval_value_arg(first, env, depth + 1)?;
            let hex = match val {
                Value::Color(c) => c,
                other => other
                    .as_str_lossy()
                    .trim_start_matches('#')
                    .to_string(),
            };
            let children = eval_children_args(&args[1..], env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Background { hex, children }]))
        }
        "font" => {
            let first = args
                .first()
                .ok_or_else(|| err("font requires a family argument"))?;
            let family = eval_value_arg(first, env, depth + 1)?.as_str_lossy();
            let children = eval_children_args(&args[1..], env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Font { family, children }]))
        }
        "font-size" => {
            let first = args
                .first()
                .ok_or_else(|| err("font-size requires a size argument"))?;
            let size = eval_value_arg(first, env, depth + 1)?.as_str_lossy();
            let children = eval_children_args(&args[1..], env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::FontSize { size, children }]))
        }
        "ul" => {
            let items = eval_list_items_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::UnorderedList(items)]))
        }
        "ol" => {
            let items = eval_list_items_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::OrderedList(items)]))
        }
        "table" => {
            let mut rows = Vec::new();
            let mut local_env = env.clone();
            for arg in args {
                let row_expr = match arg {
                    CallArg::Local(e) => (*e).clone(),
                    CallArg::Spliced(t) => t.expr.clone(),
                };
                match &row_expr {
                    Expr::List(r_items) if matches!(head_name(r_items), Some("row")) => {
                        let row_env = match arg {
                            CallArg::Local(_) => local_env.clone(),
                            CallArg::Spliced(t) => t.env.clone(),
                        };
                        let mut row_exec_env = row_env.clone();
                        let row_expanded = expand_call_args(&r_items[1..], &row_env);
                        let (attrs, rest) = split_attrs_and_rest_args(
                            &row_expanded,
                            &mut row_exec_env,
                            depth + 1,
                        )?;
                        let header = attrs
                            .get("header")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let mut cells = Vec::new();
                        for cell_arg in rest {
                            let is_cell = match &cell_arg {
                                CallArg::Local(Expr::List(c_items)) => {
                                    matches!(head_name(c_items), Some("cell"))
                                }
                                CallArg::Spliced(t) => matches!(&t.expr, Expr::List(c_items) if matches!(head_name(c_items), Some("cell"))),
                                _ => false,
                            };
                            if is_cell {
                                match cell_arg {
                                    CallArg::Local(Expr::List(c_items)) => {
                                        cells.push(eval_children(
                                            &c_items[1..],
                                            &row_exec_env,
                                            depth + 1,
                                        )?);
                                    }
                                    CallArg::Spliced(t) => {
                                        if let Expr::List(c_items) = &t.expr {
                                            cells.push(eval_children(
                                                &c_items[1..],
                                                &t.env,
                                                depth + 1,
                                            )?);
                                        }
                                    }
                                    _ => {}
                                }
                            } else {
                                cells.push(eval_children_args(
                                    std::slice::from_ref(&cell_arg),
                                    &row_exec_env,
                                    depth + 1,
                                )?);
                            }
                        }
                        if matches!(arg, CallArg::Local(_)) {
                            local_env = row_exec_env;
                        }
                        rows.push(TableRow { header, cells });
                    }
                    _ => {
                        let _ = eval_call_arg(arg, &mut local_env, depth + 1)?;
                    }
                }
            }
            Ok(EvalResult::Nodes(vec![Node::Table(rows)]))
        }
        "ref" => {
            let (attrs, rest) = split_attrs_and_rest_args(args, env, depth)?;
            let has_seshao = attrs.contains_key("seshao");
            let has_uri = attrs.contains_key("uri");
            if has_seshao && has_uri {
                return Err(err("ref cannot specify both :-uri and :-seshao"));
            }
            let (uri, is_seshao) = if let Some(s) = attrs.get("seshao") {
                let raw = s.as_str_lossy();
                if raw.ends_with('/') {
                    return Err(err("ref :-seshao does not support directory paths"));
                }
                if let Some(ext) = Path::new(&raw).extension().and_then(|e| e.to_str())
                    && !matches!(ext, "seshao" | "html" | "txt" | "gmi" | "gopher")
                {
                    return Err(err(format!(
                        "ref :-seshao does not support '.{ext}' (expected none or .html/.txt/.gmi/.gopher/.seshao)"
                    )));
                }
                (raw, true)
            } else if let Some(u) = attrs.get("uri") {
                (u.as_str_lossy(), false)
            } else {
                return Err(err("ref requires :-uri or :-seshao"));
            };
            let with = if let Some(w) = attrs.get("with") {
                if !is_seshao {
                    return Err(err("ref :-with is only supported with :-seshao"));
                }
                let raw = w.as_str_lossy();
                let clean = strip_colon(&raw).to_string();
                if clean.is_empty() {
                    return Err(err("ref :-with requires a macro name"));
                }
                Some(clean)
            } else {
                None
            };
            let inline = attrs.get("inline").and_then(Value::as_bool);
            let mut children = eval_children_args(&rest, env, depth)?;
            if children.is_empty()
                && let Some(lbl) = attrs.get("text")
            {
                children.push(Node::Text(lbl.as_str_lossy()));
            }
            Ok(EvalResult::Nodes(vec![Node::Ref {
                uri,
                is_seshao,
                with,
                inline,
                children,
            }]))
        }
        "image" => {
            let (attrs, rest) = split_attrs_and_rest_args(args, env, depth)?;
            let uri = attrs
                .get("uri")
                .map(Value::as_str_lossy)
                .ok_or_else(|| err("image requires :-uri"))?;
            let inline = attrs.get("inline").and_then(Value::as_bool);
            let mut alt = attrs
                .get("text")
                .or_else(|| attrs.get("alt"))
                .map(Value::as_str_lossy)
                .unwrap_or_default();
            if alt.is_empty() && !rest.is_empty() {
                let nodes = eval_children_args(&rest, env, depth)?;
                for n in nodes {
                    collect_plain_text(&n, &mut alt);
                }
            }
            Ok(EvalResult::Nodes(vec![Node::Image { uri, alt, inline }]))
        }
        "note" => {
            let children = eval_children_args(args, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Note(children)]))
        }
        "custom-logic" => {
            let first = args
                .first()
                .ok_or_else(|| err("custom-logic requires an identifier"))?;
            let id = eval_value_arg(first, env, depth + 1)?.as_str_lossy();
            let (attrs, _) = split_attrs_and_rest_args(&args[1..], env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::CustomLogic { id, attrs }]))
        }
        other => {
            let (_attrs, rest) = split_attrs_and_rest_args(args, env, depth)?;
            let children = eval_children_args(&rest, env, depth)?;
            Ok(EvalResult::Nodes(vec![Node::Unknown {
                name: other.to_string(),
                children,
            }]))
        }
    }
}

fn eval_list_items_args(
    args: &[CallArg<'_>],
    env: &Env,
    depth: usize,
) -> Result<Vec<Node>, EvalError> {
    let mut local_env = env.clone();
    let mut items = Vec::new();
    for arg in args {
        match eval_call_arg(arg, &mut local_env, depth + 1)? {
            EvalResult::Nodes(ns) if ns.len() == 1 => items.push(ns.into_iter().next().unwrap()),
            EvalResult::Nodes(ns) if !ns.is_empty() => items.push(Node::Group(ns)),
            EvalResult::Val(v) => items.push(Node::Text(v.as_str_lossy())),
            _ => {}
        }
    }
    Ok(items)
}

fn collect_plain_text(node: &Node, out: &mut String) {
    match node {
        Node::Text(s) => out.push_str(s),
        Node::Group(ns)
        | Node::Section { children: ns, .. }
        | Node::Heading { children: ns, .. }
        | Node::Quote(ns)
        | Node::Italic(ns)
        | Node::Bold(ns)
        | Node::Strikethrough(ns)
        | Node::Literal(ns)
        | Node::Foreground { children: ns, .. }
        | Node::Background { children: ns, .. }
        | Node::Font { children: ns, .. }
        | Node::FontSize { children: ns, .. }
        | Node::UnorderedList(ns)
        | Node::OrderedList(ns)
        | Node::Ref { children: ns, .. }
        | Node::Note(ns)
        | Node::Unknown { children: ns, .. } => {
            for n in ns {
                collect_plain_text(n, out);
            }
        }
        Node::LiteralBlock { content, .. } => out.push_str(content),
        Node::Image { alt, .. } => out.push_str(alt),
        Node::Line | Node::Table(_) | Node::CustomLogic { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gruvbox_theme_shadows_without_recursion_and_cascades() {
        let src = r#"
        (def :gruvbox (:input)
          ((def :heading (:level :body) ()
             (heading :level (foreground (# 458899) :body)))
           (def :italic (:body) ()
             (italic (foreground (# 345678) :body))))
          (input))

        (metadata :-title [Test] :-created-at (= 2026-12-27))
        (gruvbox
          (heading (+ 1) (italic (text [Hello]))))
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(doc.title().as_deref(), Some("Test"));
        assert_eq!(
            doc.metadata.get("created-at"),
            Some(&Value::Date("2026-12-27".into()))
        );
        assert_eq!(
            doc.body,
            vec![Node::Heading {
                level: 1,
                children: vec![Node::Foreground {
                    hex: "458899".into(),
                    children: vec![Node::Italic(vec![Node::Foreground {
                        hex: "345678".into(),
                        children: vec![Node::Text("Hello".into())],
                    }])],
                }],
            }]
        );
    }

    #[test]
    fn dynamic_value_slots_override_inside_lexical_macros() {
        let src = r#"
        (* :heading-color (# 458588))
        (def :heading (:level :body) ()
          (heading :level (foreground (* :heading-color) :body)))
        (def :dark (:input)
          ((* :heading-color (# 83a598)))
          (input))

        (heading (+ 1) (text [Light]))
        (dark (heading (+ 1) (text [Dark])))
        (heading (+ 1) (text [Light again]))
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Heading {
                    level: 1,
                    children: vec![Node::Foreground {
                        hex: "458588".into(),
                        children: vec![Node::Text("Light".into())],
                    }],
                },
                Node::Heading {
                    level: 1,
                    children: vec![Node::Foreground {
                        hex: "83a598".into(),
                        children: vec![Node::Text("Dark".into())],
                    }],
                },
                Node::Heading {
                    level: 1,
                    children: vec![Node::Foreground {
                        hex: "458588".into(),
                        children: vec![Node::Text("Light again".into())],
                    }],
                },
            ]
        );
    }

    #[test]
    fn root_background_and_foreground_do_not_leak_from_nested_scopes() {
        let src = r#"
        (* :background (# fbf1c7))
        (* :foreground (# 3c3836))
        (* :font [serif])
        (* :font-size (+ 1))
        (def :dark (:input)
          ((* :background (# 282828))
           (* :foreground (# ebdbb2))
           (* :font [monospace])
           (* :font-size (+ 1.25)))
          (background (* :background) (foreground (* :foreground) (input))))

        (text [normal])
        (dark (text [inline dark]))
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(doc.page_background.as_deref(), Some("fbf1c7"));
        assert_eq!(doc.page_foreground.as_deref(), Some("3c3836"));
        assert_eq!(doc.page_font.as_deref(), Some("serif"));
        assert_eq!(doc.page_font_size.as_deref(), Some("1"));

        let wrapped = eval_document_str_with(src, Env::new(), Some("dark")).unwrap();
        assert_eq!(wrapped.page_background.as_deref(), Some("282828"));
        assert_eq!(wrapped.page_foreground.as_deref(), Some("ebdbb2"));
        assert_eq!(wrapped.page_font.as_deref(), Some("monospace"));
        assert_eq!(wrapped.page_font_size.as_deref(), Some("1.25"));
    }

    #[test]
    fn clear_namespace_is_scoped_deeper_only() {
        let src = r#"
        (def :italic (:x) () (bold :x))
        (def :raw (:x) ((clear-namespace)) (x))
        (italic [before])
        (raw (italic [inside]))
        (italic [after])
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Bold(vec![Node::Text("before".into())]),
                Node::Italic(vec![Node::Text("inside".into())]),
                Node::Bold(vec![Node::Text("after".into())]),
            ]
        );
    }

    #[test]
    fn clear_namespace_with_symbol_clears_only_targeted_binding() {
        let src = r#"
        (def :italic (:x) () (bold :x))
        (def :strikethrough (:x) () (literal :x))
        (def :reset-italic (:x) ((clear-namespace :italic)) (x))
        (reset-italic ((italic [plain]) (strikethrough [kept])))
        (italic [still-bold])
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Italic(vec![Node::Text("plain".into())]),
                Node::Literal(vec![Node::Text("kept".into())]),
                Node::Bold(vec![Node::Text("still-bold".into())]),
            ]
        );
    }

    #[test]
    fn wildcard_param_cannot_be_referenced() {
        let src = r#"
        (def :bad (:_) () (text :_))
        (bad [oops])
        "#;
        assert!(eval_document_str(src, Env::new()).is_err());
    }

    #[test]
    fn grouping_in_ul_keeps_multi_node_item_together() {
        let src = r#"
        (ul
          ((text [cool ]) (italic (text [beans])))
          (text [second]))
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![Node::UnorderedList(vec![
                Node::Group(vec![
                    Node::Text("cool ".into()),
                    Node::Italic(vec![Node::Text("beans".into())]),
                ]),
                Node::Text("second".into()),
            ])]
        );
    }

    #[test]
    fn ref_distinguishes_seshao_from_literal_uri() {
        let src = r#"
        (ref :-seshao [/coolbeanz] (text [internal]))
        (ref :-uri [/raw.seshao] (text [literal]))
        "#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Ref {
                    uri: "/coolbeanz".into(),
                    is_seshao: true,
                    with: None,
                    inline: None,
                    children: vec![Node::Text("internal".into())],
                },
                Node::Ref {
                    uri: "/raw.seshao".into(),
                    is_seshao: false,
                    with: None,
                    inline: None,
                    children: vec![Node::Text("literal".into())],
                },
            ]
        );
    }

    #[test]
    fn with_wrapper_applies_to_target_document_and_preserves_metadata() {
        let src = r#"
        (def :alt (:input)
          ((def :italic (:b) () (bold :b)))
          (input))
        (metadata :-title [Wrapped])
        (italic [hi])
        "#;
        let doc = eval_document_str_with(src, Env::new(), Some("alt")).unwrap();
        assert_eq!(doc.title().as_deref(), Some("Wrapped"));
        assert_eq!(doc.body, vec![Node::Bold(vec![Node::Text("hi".into())])]);
        assert!(eval_document_str_with(src, Env::new(), Some("missing")).is_err());
    }

    #[test]
    fn ref_with_requires_seshao() {
        let ok = r#"(ref :-seshao [/coolbeanz] :-with :gruvbox (text [ok]))"#;
        let doc = eval_document_str(ok, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![Node::Ref {
                uri: "/coolbeanz".into(),
                is_seshao: true,
                with: Some("gruvbox".into()),
                inline: None,
                children: vec![Node::Text("ok".into())],
            }]
        );

        let bad = r#"(ref :-uri [/coolbeanz.seshao] :-with :gruvbox (text [bad]))"#;
        assert!(eval_document_str(bad, Env::new()).is_err());
    }

    #[test]
    fn ref_rejects_both_keys_dir_and_unsupported_ext() {
        let both = r#"(ref :-uri [/a] :-seshao [/b] [x])"#;
        assert!(eval_document_str(both, Env::new()).is_err());

        let dir = r#"(ref :-seshao [/sub/] [x])"#;
        assert!(eval_document_str(dir, Env::new()).is_err());

        let png = r#"(ref :-seshao [/coolbeanz.png] [x])"#;
        assert!(eval_document_str(png, Env::new()).is_err());

        for ok in [
            r#"(ref :-seshao [/coolbeanz] [x])"#,
            r#"(ref :-seshao [/coolbeanz.html] [x])"#,
            r#"(ref :-seshao [/coolbeanz.txt] [x])"#,
            r#"(ref :-seshao [/coolbeanz.gmi] [x])"#,
            r#"(ref :-seshao [/coolbeanz.gopher] [x])"#,
            r#"(ref :-seshao [/coolbeanz.seshao] [x])"#,
        ] {
            assert!(eval_document_str(ok, Env::new()).is_ok(), "failed: {ok}");
        }
    }

    #[test]
    fn italics_alias_is_not_builtin() {
        let src = r#"(italics [text])"#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![Node::Unknown {
                name: "italics".into(),
                children: vec![Node::Text("text".into())],
            }]
        );
    }

    #[test]
    fn rest_param_wraps_ref_preserving_all_options() {
        let src = r#"
(def :ref (:rest :args) ()
  (foreground (# 8ec07c) (ref :args)))
(ref :-uri [https://example.com] :-inline :true [Example])
(ref :-seshao [/index] :-with :dark [Dark])
"#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Foreground {
                    hex: "8ec07c".into(),
                    children: vec![Node::Ref {
                        uri: "https://example.com".into(),
                        is_seshao: false,
                        with: None,
                        inline: Some(true),
                        children: vec![Node::Text("Example".into())],
                    }],
                },
                Node::Foreground {
                    hex: "8ec07c".into(),
                    children: vec![Node::Ref {
                        uri: "/index".into(),
                        is_seshao: true,
                        with: Some("dark".into()),
                        inline: None,
                        children: vec![Node::Text("Dark".into())],
                    }],
                },
            ]
        );
    }

    #[test]
    fn rest_param_with_fixed_and_wildcard_and_hygienic_forwarding() {
        let src = r#"
(def :ext-link (:url :rest :args) ()
  (ref :-uri :url :args))
(def :outer (:u :rest :more) ()
  (ext-link :u :more))
(outer [https://example.com] :-inline :false [Hi])
(def :drop-first (:_ :rest :tail) ()
  (bold :tail))
(drop-first [ignored] [A] [B])
(drop-first [only-one])
"#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Ref {
                    uri: "https://example.com".into(),
                    is_seshao: false,
                    with: None,
                    inline: Some(false),
                    children: vec![Node::Text("Hi".into())],
                },
                Node::Bold(vec![Node::Text("A".into()), Node::Text("B".into())]),
                Node::Bold(vec![]),
            ]
        );
    }

    #[test]
    fn rest_param_validation_errors() {
        assert!(eval_document_str("(def :bad (:rest) () (text [x]))", Env::new()).is_err());
        assert!(eval_document_str("(def :bad (:rest :a :b) () (text [x]))", Env::new()).is_err());
        let src = "(def :need1 (:a :rest :more) () (text :a :more))\n(need1)";
        assert!(eval_document_str(src, Env::new()).is_err());
    }

    #[test]
    fn rest_param_splices_in_grouped_body_and_direct_body() {
        let src = r#"
(def :seq (:rest :body) () ((text [pre:]) :body))
(seq [one] [two])
(def :pass (:rest :body) () :body)
(pass [alpha] [beta])
"#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Text("pre:".into()),
                Node::Text("one".into()),
                Node::Text("two".into()),
                Node::Text("alpha".into()),
                Node::Text("beta".into()),
            ]
        );
    }

    #[test]
    fn strict_colon_rule_rejects_bare_binders_and_keeps_bare_atoms_literal() {
        assert!(eval_document_str("(def foo () () (text [x]))", Env::new()).is_err());
        assert!(eval_document_str("(def :foo (x) () :x)", Env::new()).is_err());
        assert!(eval_document_str("(def :foo (:rest args) () :args)", Env::new()).is_err());
        assert!(eval_document_str("(* bg (# 000000))", Env::new()).is_err());
        assert!(eval_document_str("(* :bg (# 000000))\n(* bg)", Env::new()).is_err());
        assert!(eval_document_str("(clear-namespace foo)", Env::new()).is_err());

        // Outside head position, bare `x` is a literal atom even when `:x` is bound.
        let src = "(def :echo (:x) () (text :x [ ] x))\n(echo [hi])";
        let doc = eval_document_str(src, Env::new()).unwrap();
        assert_eq!(
            doc.body,
            vec![
                Node::Text("hi".into()),
                Node::Text(" ".into()),
                Node::Text("x".into()),
            ]
        );
    }
}
