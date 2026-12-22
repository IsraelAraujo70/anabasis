//! Native overrides for the remaining operators of the bundled community modules (port of the rest
//! of community.ts; the hot operators live in stdlib.rs). Host access (files, environment, processes)
//! goes through `ev.host` only.
use crate::eval::Evaluator;
use crate::intern::*;
use crate::modules::NativeFn;
use crate::stdlib::js_names;
use crate::value::*;
use std::cmp::Ordering;
use std::rc::Rc;

pub type Ov = (&'static str, &'static str, u32, bool, NativeFn);

const ORD: [&str; 5] = ["first", "second", "third", "fourth", "fifth"];
fn fail<T>(msg: String) -> R<T> {
    module_err(msg)
}
fn arg_err<T>(i: usize, op: &str, what: &str, v: &Value) -> R<T> {
    fail(format!("The {} argument of {} should be a {}, but instead it is:\n{}", ORD[i], op, what, fmt(v)))
}
fn one_arg_err<T>(op: &str, what: &str, v: &Value) -> R<T> {
    fail(format!("The argument of {} should be a {}, but instead it is:\n{}", op, what, fmt(v)))
}
fn not_in_domain<T>(i: usize, op: &str, s: &Value, v: i64) -> R<T> {
    fail(format!("The {} argument of {} must be in the domain of its first argument:\n{}\n, but instead it is\n{}", ORD[i], op, fmt(s), v))
}
fn int(v: &Value, op: &str, i: usize) -> R<i64> {
    match v {
        Value::Int(x) => Ok(*x),
        _ => fail(format!("The {} argument of {} should be an integer, but instead it is:\n{}", ORD[i], op, fmt(v))),
    }
}
fn seq<'a>(v: &'a Value, op: &str, i: usize) -> R<&'a Rc<TupleV>> {
    match v {
        Value::Tuple(t) => Ok(t),
        _ => fail(format!("The {} argument of {} should be a sequence, but instead it is:\n{}", ORD[i], op, fmt(v))),
    }
}
fn string(v: &Value, op: &str, i: usize) -> R<Rc<str>> {
    match v {
        Value::Str(s) => Ok(str_of(*s)),
        _ => arg_err(i, op, "string", v),
    }
}
fn mk_str(s: &str) -> Value {
    Value::Str(str_id(s))
}
fn tuple_of(v: Vec<Value>) -> Value {
    if v.is_empty() { empty_tuple() } else { Value::Tuple(TupleV::rc(v)) }
}
fn expect_bool(v: Value, i: usize, op: &str, what: &str, test: &Value) -> R<bool> {
    match v {
        Value::Bool(b) => Ok(b),
        _ => arg_err(i, op, what, test),
    }
}
fn unlazy(ev: &Evaluator, v: &Value) -> R<Value> {
    match v {
        Value::LazyFcn(f) => f.force(ev),
        v => Ok(v.clone()),
    }
}
fn read_text(ev: &Evaluator, path: &str) -> R<String> {
    let h = ev.host.borrow().clone();
    if !h.exists(path) {
        return fail(format!("{} (No such file or directory)", path));
    }
    match h.read_file(path) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
        Err(e) => fail(e),
    }
}
fn host_write(r: Result<(), String>) -> R<()> {
    crate::intern::note_effect();
    match r {
        Ok(()) => Ok(()),
        Err(e) => fail(e),
    }
}
/// A failure of one of TLC's Java overrides, as TLC reports it.
fn java_err<T>(method: &str, e: &str) -> R<T> {
    eval_err(format!("Attempted to apply the operator overridden by the Java method\n{},\nbut it produced the following error:\n{}", method, e))
}
/// What Java's NoSuchFileException says of a file in a directory that is not there: the path alone.
fn no_such_file(e: &str) -> Option<&str> {
    e.strip_suffix(" (No such file or directory)")
}
/// CSVWrite and CSVWriteRecord append with java.nio's Files.write, which does not make the directory.
fn csv_append(ev: &Evaluator, method: &str, path: &str, text: &str) -> R<()> {
    crate::intern::note_effect();
    match ev.host.borrow().append_file(path, text.as_bytes()) {
        Ok(()) => Ok(()),
        Err(e) => java_err(method, no_such_file(&e).unwrap_or(&e)),
    }
}
fn split_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.replace("\r\n", "\n").split(['\n', '\r']).map(|s| s.to_string()).collect();
    if lines.last().map_or(false, |l| l.is_empty()) {
        lines.pop();
    }
    lines
}

// ---- sequences ----
fn sub_seq_index(s: &[Value], t: &[Value], from: usize) -> R<Option<usize>> {
    let mut i = from;
    while i + s.len() <= t.len() {
        let mut ok = true;
        for j in 0..s.len() {
            if !val_eq(&t[i + j], &s[j])? {
                ok = false;
                break;
            }
        }
        if ok {
            return Ok(Some(i));
        }
        i += 1;
    }
    Ok(None)
}
fn select_in(ev: &Evaluator, a: &[Value], op: &str, last: bool, sub: bool) -> R<Value> {
    // anabasis: force finite LazyFcn sequence arguments, as TLC does (#157).
    let v0 = unlazy(ev, &a[0])?;
    let s = match &v0 {
        Value::Tuple(t) => t,
        v => return arg_err(0, op, "sequence", v),
    };
    let test = &a[if sub { 3 } else { 1 }];
    let (mut from, mut to) = (1i64, s.len() as i64);
    if sub {
        from = match &a[1] {
            Value::Int(x) => *x,
            v => return arg_err(1, op, "natural", v),
        };
        to = match &a[2] {
            Value::Int(x) => *x,
            v => return arg_err(2, op, "natural", v),
        };
        if from > to {
            return Ok(Value::Int(0));
        }
        if from < 1 || from > s.len() as i64 {
            return not_in_domain(1, op, &v0, from);
        }
        if to < 1 || to > s.len() as i64 {
            return not_in_domain(2, op, &v0, to);
        }
    }
    let what = if last { "boolean-valued function" } else { "boolean-valued operator" };
    let pos = if sub { 3 } else { 2 }; // TLC reports "third" for the two-argument variants
    let hit = |i: i64| -> R<bool> { expect_bool(ev.apply_op(test, std::slice::from_ref(&s[(i - 1) as usize]))?, pos, op, what, test) };
    if last {
        let mut i = to;
        while i >= from {
            if hit(i)? {
                return Ok(Value::Int(i));
            }
            i -= 1;
        }
    } else {
        for i in from..=to {
            if hit(i)? {
                return Ok(Value::Int(i));
            }
        }
    }
    Ok(Value::Int(0))
}

// ---- graphs (Graphs and UndirectedGraphs share AbstractGraphs.java) ----
// anabasis: index nodes by position in g.nodes.elems() via bsearch (val_eq/compare), never fmt(v),
// and force LazyFcn edges, so distinct representations of equal values (e.g. 1..2 vs {1, 2}) match TLC (#157).
type Endpoints = fn(&Evaluator, &Value) -> R<Option<(Value, Value)>>;
fn tuple_edge(ev: &Evaluator, e: &Value) -> R<Option<(Value, Value)>> {
    let e = unlazy(ev, e)?;
    Ok(match e {
        Value::Tuple(t) if t.len() == 2 => Some((t[0].clone(), t[1].clone())),
        _ => None,
    })
}
fn pair_edge(_ev: &Evaluator, e: &Value) -> R<Option<(Value, Value)>> {
    Ok(match e {
        Value::Set(s) if s.enumerable() => {
            let x = s.elems()?;
            if x.is_empty() || x.len() > 2 { None } else { Some((x[0].clone(), if x.len() == 2 { x[1].clone() } else { x[0].clone() })) }
        }
        _ => None,
    })
}
struct Graph {
    nodes: Rc<SetV>,
    edges: Vec<Value>,
}
fn to_graph(ev: &Evaluator, op: &str, pos: usize, kind: &str, v: &Value) -> R<Graph> {
    // anabasis: force finite LazyFcn graph records, as TLC does (#157).
    let v = unlazy(ev, v)?;
    let r = match &v {
        Value::Record(r) => r,
        _ => return arg_err(pos, op, &format!("{} record with a node and an edge field", kind), &v),
    };
    let node = match r.get(str_id("node")) {
        Some(Value::Set(s)) => s.clone(),
        _ => return arg_err(pos, op, &format!("{} record whose node field is a set", kind), &v),
    };
    let edge = match r.get(str_id("edge")) {
        Some(Value::Set(s)) => s.clone(),
        _ => return arg_err(pos, op, &format!("{} record whose edge field is a set", kind), &v),
    };
    node.elems()?;
    Ok(Graph { nodes: node, edges: edge.elems()?.to_vec() })
}
#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Forward,
    Transpose,
    Symmetric,
}
/// A node is its index in the sorted node set: two values that are equal are one node however they
/// print (`1..2` and `{1, 2}`). An arc keeps the value its edge gives the node too, which is the one a
/// path shows, as in TLC.
type Arc = (usize, Value);
impl Graph {
    fn node(&self, v: &Value) -> R<Option<usize>> {
        bsearch(self.nodes.elems()?, v)
    }
    /// The two ends of an edge. None for an element of the edge set that is no edge or leaves the node set.
    fn ends(&self, ev: &Evaluator, parse: Endpoints, e: &Value) -> R<Option<(Arc, Arc)>> {
        let Some((from, to)) = parse(ev, e)? else { return Ok(None) };
        let Some(i) = self.node(&from)? else { return Ok(None) };
        let Some(j) = self.node(&to)? else { return Ok(None) };
        Ok(Some(((i, from), (j, to))))
    }
}
fn adjacency(ev: &Evaluator, g: &Graph, parse: Endpoints, mode: Mode) -> R<Vec<Vec<Arc>>> {
    let mut adj = vec![vec![]; g.nodes.elems()?.len()];
    for e in &g.edges {
        let Some((mut from, mut to)) = g.ends(ev, parse, e)? else { continue };
        if mode == Mode::Transpose {
            std::mem::swap(&mut from, &mut to);
        }
        if mode == Mode::Symmetric && from.0 != to.0 {
            adj[to.0].push(from.clone());
        }
        adj[from.0].push(to);
    }
    Ok(adj)
}
fn reachable(source: usize, adj: &[Vec<Arc>]) -> Vec<bool> {
    let mut visited = vec![false; adj.len()];
    visited[source] = true;
    let mut frontier = vec![source];
    while let Some(cur) = frontier.pop() {
        for &(succ, _) in &adj[cur] {
            if !visited[succ] {
                visited[succ] = true;
                frontier.push(succ);
            }
        }
    }
    visited
}
fn simple_path(ev: &Evaluator, kind: &str, parse: Endpoints, mode: Mode, graph: &Value) -> R<Value> {
    let g = to_graph(ev, "SimplePath", 0, kind, graph)?;
    let adj = adjacency(ev, &g, parse, mode)?;
    let mut paths: Vec<Value> = vec![];
    let mut path: Vec<Value> = vec![];
    let mut visited = vec![false; adj.len()];
    fn extend(cur: usize, adj: &[Vec<Arc>], paths: &mut Vec<Value>, path: &mut Vec<Value>, visited: &mut [bool]) {
        paths.push(Value::Tuple(TupleV::rc(path.clone())));
        for (succ, v) in &adj[cur] {
            if visited[*succ] {
                continue;
            }
            visited[*succ] = true;
            path.push(v.clone());
            extend(*succ, adj, paths, path, visited);
            path.pop();
            visited[*succ] = false;
        }
    }
    for (i, start) in g.nodes.elems()?.iter().enumerate() {
        path.push(start.clone());
        visited[i] = true;
        extend(i, &adj, &mut paths, &mut path, &mut visited);
        visited[i] = false;
        path.pop();
    }
    mk_set(paths)
}
fn are_connected_in(ev: &Evaluator, kind: &str, parse: Endpoints, mode: Mode, m: &Value, n: &Value, graph: &Value) -> R<Value> {
    let g = to_graph(ev, "AreConnectedIn", 2, kind, graph)?;
    let Some(m) = g.node(m)? else { return Ok(Value::Bool(false)) };
    let Some(n) = g.node(n)? else { return Ok(Value::Bool(false)) };
    Ok(Value::Bool(m == n || reachable(m, &adjacency(ev, &g, parse, mode)?)[n]))
}

// ---- JSON (Json.java, which uses Gson) ----
fn json_str(s: &str, o: &mut String) {
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\t' => o.push_str("\\t"),
            '\x08' => o.push_str("\\b"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\x0c' => o.push_str("\\f"),
            c if (c as u32) < 0x20 || c as u32 == 0x2028 || c as u32 == 0x2029 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
}
fn json_unsupported<T>(v: &Value) -> R<T> {
    eval_err(format!("Cannot convert value: unsupported value type ({})", fmt(v)))
}
fn json_arr(ev: &Evaluator, xs: &[Value], o: &mut String) -> R<()> {
    o.push('[');
    for (i, x) in xs.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        json_node(ev, x, o)?;
    }
    o.push(']');
    Ok(())
}
fn json_obj(ev: &Evaluator, keys: &[Value], vals: &[Value], o: &mut String) -> R<()> {
    // Gson's JsonObject: a repeated key keeps its position, the last value wins
    let mut m: Vec<(String, String)> = vec![];
    for i in 0..keys.len() {
        let k = match &keys[i] {
            Value::Str(s) => str_of(*s).to_string(),
            v => fmt(v),
        };
        let mut v = String::new();
        json_node(ev, &vals[i], &mut v)?;
        match m.iter_mut().find(|x| x.0 == k) {
            Some(e) => e.1 = v,
            None => m.push((k, v)),
        }
    }
    o.push('{');
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        json_str(k, o);
        o.push(':');
        o.push_str(v);
    }
    o.push('}');
    Ok(())
}
fn json_node(ev: &Evaluator, v: &Value, o: &mut String) -> R<()> {
    match v {
        Value::Str(s) => json_str(&str_of(*s), o),
        Value::Int(i) => o.push_str(&i.to_string()),
        Value::Bool(b) => o.push_str(if *b { "true" } else { "false" }),
        Value::Tuple(t) => json_arr(ev, t, o)?,
        Value::Record(r) => {
            let keys: Vec<Value> = r.names.iter().map(|n| Value::Str(*n)).collect();
            json_obj(ev, &keys, &r.vals, o)?
        }
        Value::Fcn(f) => json_obj(ev, &f.dom, &f.vals, o)?,
        Value::Model(m) => json_str(&str_of(*m), o),
        Value::LazyFcn(lf) => match lf.force(ev)? {
            Value::LazyFcn(_) => return json_unsupported(v),
            f => json_node(ev, &f, o)?,
        },
        Value::Set(s) if s.enumerable() => json_arr(ev, s.elems()?, o)?,
        _ => return json_unsupported(v),
    }
    Ok(())
}
fn to_json(ev: &Evaluator, v: &Value) -> R<String> {
    let mut o = String::new();
    json_node(ev, v, &mut o)?;
    Ok(o)
}

// A format specifier of java.util.Formatter, %(\d+\$)?([-#+ 0,(<]*)(\d+)?(\.\d+)?([a-zA-Z%]): its numbers as
// written, and the position after it.
struct Spec {
    idx: Option<String>,
    flags: String,
    width: Option<String>,
    prec: Option<String>,
    conv: char,
    end: usize,
}
// None where no specifier starts at `start` (a '%')
fn format_spec(t: &[char], start: usize) -> Option<Spec> {
    let digits = |mut j: usize| {
        while j < t.len() && t[j].is_ascii_digit() {
            j += 1;
        }
        j
    };
    let ds = start + 1;
    let mut j = digits(ds);
    let mut idx = None;
    if j > ds && j < t.len() && t[j] == '$' {
        idx = Some(t[ds..j].iter().collect());
        j += 1;
    } else {
        j = ds;
    }
    let fs = j;
    while j < t.len() && "-#+ 0,(<".contains(t[j]) {
        j += 1;
    }
    let flags = t[fs..j].iter().collect();
    let ws = j;
    j = digits(ws);
    let width = (j > ws).then(|| t[ws..j].iter().collect());
    let mut prec = None;
    if j + 1 < t.len() && t[j] == '.' && t[j + 1].is_ascii_digit() {
        let ps = j + 1;
        j = digits(ps);
        prec = Some(t[ps..j].iter().collect());
    }
    if j >= t.len() || !(t[j].is_ascii_alphabetic() || t[j] == '%') {
        return None;
    }
    Some(Spec { idx, flags, width, prec, conv: t[j], end: j + 1 })
}

/// The exception (class, message) that java.util.Formatter throws for this format before it formats
/// anything: it reads every specifier first, and refuses a width, precision or argument index that is
/// not an int.
pub(crate) fn java_format_refused(template: &str) -> Option<(&'static str, String)> {
    let t: Vec<char> = template.chars().collect();
    let too_big = |n: &Option<String>| n.as_ref().map_or(false, |n| n.parse::<i32>().is_err());
    let mut i = 0;
    while i < t.len() {
        let sp = if t[i] == '%' { format_spec(&t, i) } else { None };
        let Some(sp) = sp else {
            i += 1;
            continue;
        };
        if too_big(&sp.idx) {
            return Some(("java.util.IllegalFormatArgumentIndexException", "Format argument index: (not representable as int)".into()));
        }
        if too_big(&sp.width) {
            return Some(("java.util.IllegalFormatWidthException", i32::MIN.to_string()));
        }
        if too_big(&sp.prec) {
            return Some(("java.util.IllegalFormatPrecisionException", i32::MIN.to_string()));
        }
        // (Java stops at a conversion it does not know, and that error is java_format's to report)
        if !"bBhHsScCdoxXeEfgGaAtT%n".contains(sp.conv) {
            return None;
        }
        i = sp.end;
    }
    None
}

// java_format for the Java method `method` of TLC, which reports what Formatter refuses as its error.
fn java_format_in(method: &str, template: &str, params: &[String]) -> R<String> {
    match java_format_refused(template) {
        Some((_, msg)) => java_err(method, &msg),
        None => java_format(template, params),
    }
}

// java.lang.String.format for the conversions that make sense with string arguments.
pub(crate) fn java_format(template: &str, params: &[String]) -> R<String> {
    if let Some((class, msg)) = java_format_refused(template) {
        return fail(format!("{}: {}", class, msg));
    }
    let t: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut next = 0usize;
    let mut i = 0;
    while i < t.len() {
        if t[i] != '%' {
            out.push(t[i]);
            i += 1;
            continue;
        }
        let start = i;
        let Some(sp) = format_spec(&t, i) else {
            // not a format specifier
            out.push('%');
            i = start + 1;
            continue;
        };
        // (each fits in an int: java_format_refused)
        let idx: Option<usize> = sp.idx.and_then(|x| x.parse().ok());
        let width: Option<usize> = sp.width.and_then(|x| x.parse().ok());
        let prec: Option<usize> = sp.prec.and_then(|x| x.parse().ok());
        let (flags, conv) = (sp.flags, sp.conv);
        let all: String = t[start..sp.end].iter().collect();
        i = sp.end;
        if conv == 'n' {
            out.push('\n');
            continue;
        }
        if conv == '%' {
            out.push('%');
            continue;
        }
        if conv != 's' && conv != 'S' {
            return fail(format!("Unsupported format conversion {} (only %s, %n and %% are supported).", all));
        }
        let k: i64 = match idx {
            Some(x) => x as i64 - 1,
            None => {
                if flags.contains('<') {
                    next as i64 - 1
                } else {
                    next += 1;
                    next as i64 - 1
                }
            }
        };
        if k < 0 || k as usize >= params.len() {
            return fail(format!("Format specifier '{}' has no matching argument.", all));
        }
        let mut v: String = params[k as usize].clone();
        if let Some(p) = prec {
            v = v.chars().take(p).collect();
        }
        if conv == 'S' {
            v = v.to_uppercase();
        }
        if let Some(w) = width {
            let n = v.chars().count();
            if n < w {
                let pad = " ".repeat(w - n);
                v = if flags.contains('-') { v + &pad } else { pad + &v };
            }
        }
        out.push_str(&v);
    }
    Ok(out)
}

// ---- gzip (RFC 1952, with deflate of RFC 1951): TLC writes its binary value files compressed ----
fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
    }
    !c
}
/// `data` as a gzip file. The blocks are stored, not compressed: every gzip reader takes them, TLC's too.
fn gzip(data: &[u8]) -> Vec<u8> {
    let mut o = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let mut blocks = data.chunks(0xffff).peekable();
    if blocks.peek().is_none() {
        o.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(b) = blocks.next() {
        o.push(blocks.peek().is_none() as u8);
        o.extend_from_slice(&(b.len() as u16).to_le_bytes());
        o.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        o.extend_from_slice(b);
    }
    o.extend_from_slice(&crc32(data).to_le_bytes());
    o.extend_from_slice(&(data.len() as u32).to_le_bytes());
    o
}
/// The contents of a gzip file: its members one after the other, as java.util.zip.GZIPInputStream
/// reads them (bytes after a member that do not start another one are ignored).
fn gunzip(b: &[u8]) -> Result<Vec<u8>, String> {
    let bad = |what: &str| format!("not in GZIP format ({})", what);
    let mut out = vec![];
    let mut p = 0;
    loop {
        if b.len() < p + 10 || b[p] != 0x1f || b[p + 1] != 0x8b {
            return if p == 0 { Err(bad("no gzip header")) } else { Ok(out) };
        }
        if b[p + 2] != 8 {
            return Err(bad("unknown compression method"));
        }
        let flags = b[p + 3];
        p += 10;
        if flags & 4 != 0 {
            let n = b.get(p..p + 2).ok_or_else(|| bad("truncated header"))?;
            p += 2 + u16::from_le_bytes([n[0], n[1]]) as usize;
        }
        for bit in [8, 16] {
            // file name, comment: zero-terminated
            if flags & bit != 0 {
                p += b.get(p..).and_then(|r| r.iter().position(|&c| c == 0)).ok_or_else(|| bad("truncated header"))? + 1;
            }
        }
        if flags & 2 != 0 {
            p += 2;
        }
        let start = out.len();
        let mut bits = Bits { b, p, buf: 0, n: 0 };
        inflate(&mut bits, &mut out)?;
        p = bits.p;
        let t = b.get(p..p + 8).ok_or_else(|| bad("truncated trailer"))?;
        if u32::from_le_bytes([t[0], t[1], t[2], t[3]]) != crc32(&out[start..]) || u32::from_le_bytes([t[4], t[5], t[6], t[7]]) != (out.len() - start) as u32 {
            return Err("Corrupt GZIP trailer".into());
        }
        p += 8;
    }
}
/// The bits of a deflate stream, least significant first.
struct Bits<'a> {
    b: &'a [u8],
    p: usize,
    buf: u32,
    n: u32,
}
impl Bits<'_> {
    fn take(&mut self, n: u32) -> Result<u32, String> {
        while self.n < n {
            self.buf |= (*self.b.get(self.p).ok_or("Unexpected end of ZLIB input stream")? as u32) << self.n;
            self.p += 1;
            self.n += 8;
        }
        let v = self.buf & ((1u32 << n) - 1);
        self.buf >>= n;
        self.n -= n;
        Ok(v)
    }
}
/// A canonical Huffman code: how many codes there are of each length, and the symbols in code order.
struct Huffman {
    count: [u16; 16],
    symbol: Vec<u16>,
}
impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut count = [0u16; 16];
        for &l in lengths {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut offs = [0u16; 16];
        for l in 1..16 {
            offs[l] = offs[l - 1] + count[l - 1];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbol[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        Huffman { count, symbol }
    }
    fn decode(&self, bits: &mut Bits) -> Result<usize, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.take(1)? as i32;
            let count = self.count[len] as i32;
            if code - count < first {
                return Ok(self.symbol[(index + code - first) as usize] as usize);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid code in the compressed data".into())
    }
}
fn inflate(bits: &mut Bits, out: &mut Vec<u8>) -> Result<(), String> {
    const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
    const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    const DIST_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
    const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let bad = || "invalid compressed data".to_string();
    loop {
        let last = bits.take(1)? == 1;
        let (lit, dist) = match bits.take(2)? {
            0 => {
                // stored: the rest of the byte is skipped, then the length and its complement
                (bits.buf, bits.n) = (0, 0);
                let h = bits.b.get(bits.p..bits.p + 4).ok_or_else(bad)?;
                let n = u16::from_le_bytes([h[0], h[1]]);
                if n != !u16::from_le_bytes([h[2], h[3]]) {
                    return Err(bad());
                }
                out.extend_from_slice(bits.b.get(bits.p + 4..bits.p + 4 + n as usize).ok_or_else(bad)?);
                bits.p += 4 + n as usize;
                if last {
                    return Ok(());
                }
                continue;
            }
            1 => {
                let mut l = [8u8; 288];
                l[144..256].fill(9);
                l[256..280].fill(7);
                (Huffman::new(&l), Huffman::new(&[5u8; 30]))
            }
            2 => {
                let (nlit, ndist, ncode) = (bits.take(5)? as usize + 257, bits.take(5)? as usize + 1, bits.take(4)? as usize + 4);
                if nlit > 286 || ndist > 30 {
                    return Err(bad());
                }
                let mut cl = [0u8; 19];
                for &k in &ORDER[..ncode] {
                    cl[k] = bits.take(3)? as u8;
                }
                let code = Huffman::new(&cl);
                let mut l = vec![0u8; nlit + ndist];
                let mut i = 0;
                while i < l.len() {
                    let (rep, v) = match code.decode(bits)? {
                        s @ 0..=15 => (1, s as u8),
                        16 if i > 0 => (3 + bits.take(2)? as usize, l[i - 1]),
                        17 => (3 + bits.take(3)? as usize, 0),
                        18 => (11 + bits.take(7)? as usize, 0),
                        _ => return Err(bad()),
                    };
                    l.get_mut(i..i + rep).ok_or_else(bad)?.fill(v);
                    i += rep;
                }
                (Huffman::new(&l[..nlit]), Huffman::new(&l[nlit..]))
            }
            _ => return Err(bad()),
        };
        loop {
            match lit.decode(bits)? {
                s @ 0..=255 => out.push(s as u8),
                256 => break,
                s @ 257..=285 => {
                    let len = LEN_BASE[s - 257] as usize + bits.take(LEN_EXTRA[s - 257] as u32)? as usize;
                    let d = dist.decode(bits)?;
                    if d > 29 {
                        return Err(bad());
                    }
                    let d = DIST_BASE[d] as usize + bits.take(DIST_EXTRA[d] as u32)? as usize;
                    if d > out.len() || out.len() + len > 1 << 31 {
                        return Err(bad());
                    }
                    for _ in 0..len {
                        out.push(out[out.len() - d]);
                    }
                }
                _ => return Err(bad()),
            }
        }
        if last {
            return Ok(());
        }
    }
}

// ---- TLC's binary value format (tlc2.value.ValueOutputStream / ValueInputStream) ----
const K_BOOL: u8 = 0;
const K_INT: u8 = 1;
const K_STRING: u8 = 3;
const K_RECORD: u8 = 4;
const K_SETENUM: u8 = 5;
const K_TUPLE: u8 = 7;
const K_FCNRCD: u8 = 9;
const K_MODEL: u8 = 21;
const K_INTERVAL: u8 = 23;
const K_DUMMY: u8 = 26;
fn encode_value(ev: &Evaluator, v: &Value) -> R<Vec<u8>> {
    fn i32w(out: &mut Vec<u8>, x: i64) {
        out.extend_from_slice(&(x as i32).to_be_bytes());
    }
    fn nat(out: &mut Vec<u8>, x: usize) {
        if x > 0x7fff {
            i32w(out, -(x as i64));
        } else {
            out.extend_from_slice(&(x as u16).to_be_bytes());
        }
    }
    fn ustr(out: &mut Vec<u8>, s: &str) {
        out.push(K_STRING);
        i32w(out, 0);
        i32w(out, -1);
        let units: Vec<u16> = s.encode_utf16().collect();
        i32w(out, units.len() as i64);
        for u in units {
            out.push((u & 255) as u8);
        }
    }
    fn w(ev: &Evaluator, out: &mut Vec<u8>, x: &Value) -> R<()> {
        match x {
            Value::Bool(b) => {
                out.push(K_BOOL);
                out.push(*b as u8);
            }
            Value::Int(i) => {
                out.push(K_INT);
                i32w(out, *i);
            }
            Value::Str(s) => ustr(out, &str_of(*s)),
            Value::Tuple(t) => {
                out.push(K_TUPLE);
                nat(out, t.len());
                for e in t.iter() {
                    w(ev, out, e)?;
                }
            }
            Value::Record(r) => {
                // written as "not normalized" (negative length): TLC's field order depends on its own string table
                out.push(K_RECORD);
                i32w(out, -(r.names.len() as i64));
                for i in 0..r.names.len() {
                    ustr(out, &str_of(r.names[i]));
                    w(ev, out, &r.vals[i])?;
                }
            }
            Value::Fcn(f) => {
                out.push(K_FCNRCD);
                nat(out, f.dom.len());
                out.push(2);
                for i in 0..f.dom.len() {
                    w(ev, out, &f.dom[i])?;
                    w(ev, out, &f.vals[i])?;
                }
            }
            Value::Set(s) => match &s.k {
                SetK::Interval(lo, hi) => {
                    out.push(K_INTERVAL);
                    i32w(out, *lo);
                    i32w(out, *hi);
                }
                _ if s.enumerable() => {
                    let e = s.elems()?;
                    out.push(K_SETENUM);
                    i32w(out, -(e.len() as i64));
                    for x in e {
                        w(ev, out, x)?;
                    }
                }
                _ => return eval_err(format!("IOSerialize cannot serialize the value:\n{}", fmt(x))),
            },
            Value::LazyFcn(lf) => match lf.force(ev)? {
                Value::LazyFcn(_) => return eval_err(format!("IOSerialize cannot serialize the value:\n{}", fmt(x))),
                f => w(ev, out, &f)?,
            },
            _ => return eval_err(format!("IOSerialize cannot serialize the value:\n{}", fmt(x))),
        }
        Ok(())
    }
    let mut out = vec![];
    w(ev, &mut out, v)?;
    Ok(out)
}
struct Dec<'a> {
    b: &'a [u8],
    p: usize,
    handles: Vec<Option<Value>>,
}
impl Dec<'_> {
    fn need(&self, n: usize) -> R<()> {
        if self.p + n > self.b.len() {
            return eval_err("IODeserialize: unexpected end of file.".into());
        }
        Ok(())
    }
    fn u8(&mut self) -> R<u8> {
        self.need(1)?;
        self.p += 1;
        Ok(self.b[self.p - 1])
    }
    fn i16(&mut self) -> R<i32> {
        self.need(2)?;
        let x = i16::from_be_bytes([self.b[self.p], self.b[self.p + 1]]);
        self.p += 2;
        Ok(x as i32)
    }
    fn i32(&mut self) -> R<i32> {
        self.need(4)?;
        let x = i32::from_be_bytes([self.b[self.p], self.b[self.p + 1], self.b[self.p + 2], self.b[self.p + 3]]);
        self.p += 4;
        Ok(x)
    }
    fn nat(&mut self) -> R<i64> {
        let r = self.i16()?;
        if r >= 0 {
            return Ok(r as i64);
        }
        let lo = self.i16()? & 0xffff;
        Ok(-(((r << 16) | lo) as i64))
    }
    fn ustr(&mut self) -> R<Value> {
        self.i32()?;
        self.i32()?;
        let n = self.i32()?.max(0) as usize;
        self.need(n)?;
        let s: String = self.b[self.p..self.p + n].iter().map(|c| *c as char).collect();
        self.p += n;
        Ok(mk_str(&s))
    }
    fn handle(&self, idx: i64) -> R<Value> {
        match self.handles.get(idx.max(0) as usize) {
            Some(Some(v)) if idx >= 0 => Ok(v.clone()),
            _ => eval_err("IODeserialize: dangling back reference.".into()),
        }
    }
    fn r(&mut self) -> R<Value> {
        let kind = self.u8()?;
        match kind {
            K_BOOL => Ok(Value::Bool(self.u8()? != 0)),
            K_INT => Ok(Value::Int(self.i32()? as i64)),
            K_STRING => {
                let s = self.ustr()?;
                self.handles.push(Some(s.clone()));
                Ok(s)
            }
            K_INTERVAL => {
                let (lo, hi) = (self.i32()? as i64, self.i32()? as i64);
                Ok(Value::Set(Rc::new(SetV::new(SetK::Interval(lo, hi)))))
            }
            K_DUMMY => {
                let idx = self.nat()?;
                self.handle(idx)
            }
            K_MODEL => eval_err("IODeserialize: model values cannot be deserialized.".into()),
            K_TUPLE => {
                self.handles.push(None);
                let h = self.handles.len() - 1;
                let n = self.nat()?;
                let mut e = vec![];
                for _ in 0..n {
                    e.push(self.r()?);
                }
                let v = tuple_of(e);
                self.handles[h] = Some(v.clone());
                Ok(v)
            }
            K_SETENUM => {
                self.handles.push(None);
                let h = self.handles.len() - 1;
                let n = self.i32()?.unsigned_abs();
                let mut e = vec![];
                for _ in 0..n {
                    e.push(self.r()?);
                }
                let v = mk_set(e)?;
                self.handles[h] = Some(v.clone());
                Ok(v)
            }
            K_RECORD => {
                self.handles.push(None);
                let h = self.handles.len() - 1;
                let n = self.i32()?.unsigned_abs();
                let mut pairs = vec![];
                for _ in 0..n {
                    let name = if self.u8()? == K_DUMMY {
                        let idx = self.nat()?;
                        self.handle(idx)?
                    } else {
                        let s = self.ustr()?;
                        self.handles.push(Some(s.clone()));
                        s
                    };
                    let v = self.r()?;
                    pairs.push((name, v));
                }
                let v = make_fcn_from_pairs(pairs)?;
                self.handles[h] = Some(v.clone());
                Ok(v)
            }
            K_FCNRCD => {
                self.handles.push(None);
                let h = self.handles.len() - 1;
                let n = self.nat()?;
                let info = self.u8()?;
                let mut pairs = vec![];
                if info == 0 {
                    let lo = self.i32()? as i64;
                    self.i32()?;
                    for i in 0..n {
                        let v = self.r()?;
                        pairs.push((Value::Int(lo + i), v));
                    }
                } else {
                    for _ in 0..n {
                        let d = self.r()?;
                        let v = self.r()?;
                        pairs.push((d, v));
                    }
                }
                let v = make_fcn_from_pairs(pairs)?;
                self.handles[h] = Some(v.clone());
                Ok(v)
            }
            _ => eval_err(format!("ValueInputStream: Can not unpickle a value of kind {}", kind)),
        }
    }
}

// ---- statistics: chi-square goodness of fit (Apache Commons Math ChiSquareTest) ----
fn log_gamma(x: f64) -> f64 {
    let c = [76.18009172947146, -86.50532032941677, 24.01409824083091, -1.231739572450155, 0.1208650973866179e-2, -0.5395239384953e-5];
    let mut y = x;
    let mut tmp = x + 5.5;
    tmp -= (x + 0.5) * tmp.ln();
    let mut ser = 1.000000000190015;
    for cj in c {
        y += 1.0;
        ser += cj / y;
    }
    -tmp + (2.5066282746310005 * ser / x).ln()
}
fn regularized_gamma_p(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x < a + 1.0 {
        let mut sum = 1.0 / a;
        let mut del = sum;
        let mut ap = a;
        for _ in 0..10000 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 1e-15 {
                break;
            }
        }
        return sum * (-x + a * x.ln() - log_gamma(a)).exp();
    }
    let tiny = 1e-300;
    let mut bb = x + 1.0 - a;
    let mut c = 1.0 / tiny;
    let mut d = 1.0 / bb;
    let mut h = d;
    for i in 1..10000 {
        let an = -(i as f64) * (i as f64 - a);
        bb += 2.0;
        d = an * d + bb;
        if d.abs() < tiny {
            d = tiny;
        }
        c = bb + an / c;
        if c.abs() < tiny {
            c = tiny;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < 1e-15 {
            break;
        }
    }
    1.0 - (-x + a * x.ln() - log_gamma(a)).exp() * h
}

fn exec_result(exit: i64, stdout: &str, stderr: &str) -> Value {
    make_record(&js_names(&["exitValue", "stdout", "stderr"]), vec![Value::Int(exit), mk_str(stdout), mk_str(stderr)])
}
fn run_process(ev: &Evaluator, _op: &str, command: &[String], env: Option<&[(String, String)]>) -> R<Value> {
    crate::intern::note_effect();
    let h = ev.host.borrow().clone();
    match h.exec(command, env) {
        Ok((code, out, err)) => Ok(exec_result(code as i64, &out, &err)),
        Err(e) => fail(e),
    }
}
fn cmd_strings(v: &Value, op: &str) -> R<Vec<String>> {
    let t = match v {
        Value::Tuple(t) => t,
        _ => return one_arg_err(op, "sequence", v),
    };
    let mut out = vec![];
    for x in t.iter() {
        match x {
            Value::Str(s) => out.push(str_of(*s).to_string()),
            _ => return one_arg_err("IOExec", "sequence", x),
        }
    }
    Ok(out)
}
fn env_record(v: &Value, op: &str) -> R<Vec<(String, String)>> {
    let r = match v {
        Value::Record(r) => r,
        _ => return one_arg_err(op, "record", v),
    };
    Ok(r.names
        .iter()
        .zip(r.vals.iter())
        .map(|(n, x)| {
            (
                str_of(*n).to_string(),
                match x {
                    Value::Str(s) => str_of(*s).to_string(),
                    o => fmt(o),
                },
            )
        })
        .collect())
}

fn svg_point(x: i32, y: i32) -> Value {
    make_record(&[str_id("x"), str_id("y")], vec![Value::Int(x as i64), Value::Int(y as i64)])
}
/// SVG!SVGElemToString: `[name, attrs, children, innerText]` as `<name attrs>innerText children</name>`.
/// The text of every element becomes a string of its own, children before their parent, as in TLC
/// (which is what the order of strings depends on).
fn svg_elem(ev: &Evaluator, elem: &Value) -> R<Value> {
    let elem = unlazy(ev, elem)?;
    let r = match &elem {
        Value::Record(r) => r,
        v => return eval_err(format!("An SVG element must be a record. Value given is:\n{}", fmt(v))),
    };
    let field = |f: &str| match r.get(str_id(f)) {
        Some(v) => unlazy(ev, v),
        None => eval_err(format!("An SVG element must have the field {}:\n{}", f, fmt(&elem))),
    };
    let text = |f: &str| match field(f)? {
        Value::Str(s) => Ok(str_of(s)),
        v => eval_err(format!("The field {} of an SVG element must be a string, but it is:\n{}", f, fmt(&v))),
    };
    let name = text("name")?;
    let mut o = format!("<{}", name);
    match field("attrs")? {
        Value::Record(attrs) => {
            for (n, v) in attrs.names.iter().zip(&attrs.vals) {
                match v {
                    Value::Str(s) => o += &format!(" {}='{}'", str_of(*n).replace('_', "-"), str_of(*s)),
                    v => return eval_err(format!("The attribute {} of an SVG element must be a string, but it is:\n{}", str_of(*n), fmt(v))),
                }
            }
        }
        Value::Tuple(t) if t.is_empty() => {}
        v => return eval_err(format!("Was unable to convert element to a record: {}", fmt(&v))),
    }
    o.push('>');
    let children = match field("children")? {
        Value::Tuple(t) => t.e.clone(),
        Value::Record(c) => c.vals.clone(),
        Value::Fcn(f) => f.vals.clone(),
        v => return eval_err(format!("Was unable to convert element to a tuple or (function) record: {}", fmt(&v))),
    };
    let mut inner = String::new();
    for c in &children {
        if let Value::Str(s) = svg_elem(ev, c)? {
            inner += &str_of(s);
        }
    }
    o += &text("innerText")?.replace("<<", "&lt;&lt;").replace(">>", "&gt;&gt;");
    o += &inner;
    o += &format!("</{}>", name);
    Ok(mk_str(&o))
}

// ---- GraphViz (GraphViz.java): the id of a node is TLC's fingerprint of its value (tlc2.util.FP64) ----
/// The irreducible polynomials of TLC's FP64, by the index of `-fp`.
const FP_POLYS: [u64; 131] = [
    0x911498ae0e66bad6, 0xda8a0ba66dae0181, 0xc02f176b8f268d9f, 0xd617bb1220fc7812, 0xc6fd951ad34f9f74, 0xdd1897bd991704d4,
    0xf5394c541cbfd343, 0xb1dded37b5c7b8f7, 0xb713ff61039dc632, 0xdfb340cb2fb03d43, 0xbc3e7e4c5ecb76a3, 0xdbb4b1349cd7058a,
    0xf53e9dcb9e915cdf, 0xca5f58e90dd01848, 0x80e7ff4406891aa1, 0xab541bf881fa8571, 0xbf274e07ac5499d5, 0x939b1ea933040a4e,
    0xb791a595448d75b1, 0x8bf88d6ef85563a2, 0xecb33ec339513a53, 0xfa2d3e722db5208a, 0xb4e2058aac479d24, 0xafbd6474e7213b82,
    0x98c1694d14ffaeef, 0xe188fb5c0a125e24, 0xfa71cc3865487d80, 0x891135f7c1c94569, 0xcf77cdd16d22e3e6, 0xeb5e3a1d2e2bb4b5,
    0x92f7f5b69cd00c55, 0xa9fbbe40ca3b9ae9, 0x84a7b33d85295bde, 0xebd4680dbb6fdee2, 0xa31fc46a0583b4d0, 0xa792c94f15de3e49,
    0xd9d60a9feff4521a, 0x9227ba31dfdda04b, 0xfb4c89c607ce162d, 0xa89b3b2e01479cc0, 0xb35a0c2a28b89f7d, 0x91d0b700b99d9ec2,
    0xf0646bbda05020b0, 0xcb5d5f63ce043056, 0xd276b6a04f42a1b8, 0xbc1a7a7dbfeb47a3, 0xe138acff7a963036, 0xed860223c1557ee7,
    0x9b2491e980150ab6, 0xe7e03dd8a5b4e59e, 0xaaa3f5eac516783c, 0xfe78cc267a724180, 0xc22519a21edfac64, 0xcdb2941933fec60f,
    0xc5f485551ef38aa1, 0xa19293d250bd3335, 0xa4d4c215a50b7afe, 0xc1155176406a5070, 0xecadaa8200e123ec, 0xbacfe629d58b2f08,
    0xded991082148cb42, 0x9a0ccbe5deaa88db, 0x9a83246f342061bb, 0xb71482842297ab05, 0xf2407eeb997592bd, 0xb7b43d4b5c4c4bcc,
    0xb339a2568221ffe7, 0xdb4b6b379446ef9e, 0xe43c205bb5c0b2b6, 0xe8e1d141f19d6db0, 0xd19e8710a4ea1c86, 0x9704cecfa8d6d07b,
    0xb0a35716162c3f26, 0xa2a68c0cf56390ac, 0xe4a74bc601c95b46, 0xe668fff675595e56, 0xe0ea77ebe06fabbb, 0xa8bb94f585279523,
    0xbeb667b42b684f21, 0xd7b65410189e28af, 0x85722037beffc5b9, 0xe7e7c5f773426204, 0xa5fd0cc8e060c6f4, 0xb8f91ee9065dcf95,
    0xb4047008040f8b50, 0xecb9ab6291c8cfcc, 0xe08bb9b70caad6df, 0xd6e086a301d95d56, 0xf6a808f5f3fb9da3, 0xfa74b8a8ef86fbc5,
    0xa0b6b33ba9e6381c, 0x8c78703427873dbb, 0xc5516ea423011021, 0xb075cce8528ae7e2, 0x92e4a37979e2b13b, 0xafc9ab000ed81026,
    0xf1873f2a861a518a, 0xf885d6b35770192c, 0xd2a82f27f71f5f7e, 0xd5e7a4dd8beb2d9f, 0xbab9e7e65dc23e0f, 0xd5fc877c0bdf5b85,
    0xab428169b9f31c02, 0xb7b1351f9266d3ea, 0xfad564914328f635, 0x9623ecb1000db9bd, 0x88d371ec6644c892, 0xd0a71270573e271c,
    0xbd200d763f9d81b4, 0x8484fd96374bf2ea, 0xe0d0810749432294, 0x8ebe9dadc88658ba, 0xf6268c58993ae542, 0xd6cc88fed0d359c9,
    0xbcaddb8d40a16690, 0x92817c6db421cbf6, 0xac63721120a371b5, 0xd6cc137fdced0820, 0xf1c5fbaebb617bd7, 0xac35d78c765237a5,
    0xbd0a471fa9a23116, 0x943a7031b946a5ae, 0xe4e83520cb1aaebb, 0xe92a4b73246dd124, 0xafc1e070787c4c86, 0xdfe84d42cf06286b,
    0x8b29ec962e4b964b, 0x807eb5de812ede0f, 0xa3cd71299c8b3bfd, 0x845b8031ef886f35, 0x91f5a5fa9c5515a5,
];
/// The index given with `-fp`. TLC draws one at random when there is none; index 0 is what we use.
pub static FP_INDEX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The polynomial of that index, as TLCGet("config").fingerprint has it.
pub fn fp_poly() -> i64 {
    FP_POLYS[FP_INDEX.load(std::sync::atomic::Ordering::Relaxed)] as i64
}
/// FP64 of one polynomial: the fingerprint of a string of bytes, extended a byte at a time.
struct Fp64 {
    poly: u64,
    table: [u64; 256],
}
impl Fp64 {
    fn new(poly: u64) -> Fp64 {
        // powers of x modulo the polynomial (bit 63 is x^0), then the reduction of each top byte
        let mut power = [0u64; 72];
        let mut t = 1u64 << 63;
        for p in power.iter_mut() {
            *p = t;
            t = (t >> 1) ^ if t & 1 != 0 { poly } else { 0 };
        }
        let mut table = [0u64; 256];
        for (j, e) in table.iter_mut().enumerate() {
            for k in 0..8 {
                if j & (1 << k) != 0 {
                    *e ^= power[71 - k];
                }
            }
        }
        Fp64 { poly, table }
    }
    fn byte(&self, fp: u64, b: u8) -> u64 {
        (fp >> 8) ^ self.table[((b as u64 ^ fp) & 0xff) as usize]
    }
    fn int(&self, mut fp: u64, x: i32) -> u64 {
        for b in x.to_le_bytes() {
            fp = self.byte(fp, b);
        }
        fp
    }
    // a Java string: its length in UTF-16 units, then the low byte of each unit
    fn string(&self, mut fp: u64, s: &str) -> u64 {
        fp = self.byte(fp, 3);
        fp = self.int(fp, s.encode_utf16().count() as i32);
        for c in s.encode_utf16() {
            fp = self.byte(fp, c as u8);
        }
        fp
    }
    /// Value.fingerPrint of TLC: a function by its domain (a sequence is a function on 1..n), a set by
    /// its elements in normalized order. The numbers are the kinds of tlc2.value.ValueConstants.
    fn value(&self, ev: &Evaluator, mut fp: u64, v: &Value) -> R<u64> {
        match v {
            Value::Bool(b) => Ok(self.byte(self.byte(fp, 0), if *b { b't' } else { b'f' })),
            Value::Int(i) => Ok(self.int(self.byte(fp, 1), *i as i32)),
            Value::Str(s) => Ok(self.string(fp, &str_of(*s))),
            Value::Tuple(_) | Value::Record(_) | Value::Fcn(_) => {
                let (dom, vals) = (domain_elems(v)?, fcn_values(v)?);
                fp = self.int(self.byte(fp, 9), vals.len() as i32);
                for (d, x) in dom.iter().zip(vals) {
                    fp = self.value(ev, self.value(ev, fp, d)?, x)?;
                }
                Ok(fp)
            }
            Value::Set(s) if s.enumerable() => {
                let e = s.elems()?;
                fp = self.int(self.byte(fp, 5), e.len() as i32);
                for x in e {
                    fp = self.value(ev, fp, x)?;
                }
                Ok(fp)
            }
            Value::LazyFcn(lf) => match lf.force(ev)? {
                Value::LazyFcn(_) => eval_err(format!("DotDiGraph cannot compute TLC's fingerprint of the value:\n{}", fmt(v))),
                f => self.value(ev, fp, &f),
            },
            // TLC's fingerprint of a model value is the number its name has in the JVM's table of strings
            Value::Model(_) => eval_err(format!("DotDiGraph cannot compute TLC's fingerprint of the model value {}: it depends on TLC's internal numbering of names.", fmt(v))),
            _ => eval_err(format!("DotDiGraph cannot compute TLC's fingerprint of the value:\n{}", fmt(v))),
        }
    }
}
/// GraphViz!DotDiGraph(G, VL, EL): the graph in DOT, nodes and edges in normalized order, each node
/// named by its fingerprint and labelled with what VL and EL give, printed as TLC prints a value.
fn dot_digraph(ev: &Evaluator, a: &[Value]) -> R<Value> {
    let g = unlazy(ev, &a[0])?;
    let field = |f: &str| match &g {
        Value::Record(r) => match r.get(str_id(f)) {
            Some(Value::Set(s)) if s.enumerable() => Ok(s.clone()),
            Some(v) => eval_err(format!("The field {} of the graph given to DotDiGraph must be a finite set, but it is:\n{}", f, fmt(v))),
            None => eval_err(format!("The graph given to DotDiGraph must have the field {}:\n{}", f, fmt(&g))),
        },
        _ => eval_err(format!("An DiGraph must be a record. Value given is:\n{}", fmt(&g))),
    };
    let (nodes, edges) = (field("node")?, field("edge")?);
    let poly = FP_POLYS[FP_INDEX.load(std::sync::atomic::Ordering::Relaxed)];
    let fp = Fp64::new(poly);
    let id = |v: &Value| fp.value(ev, fp.poly, v).map(|x| x as i64);
    let mut o = String::from("digraph MyGraph {");
    for n in nodes.elems()? {
        o += &format!("{}[label={}];", id(n)?, fmt(&ev.apply_op(&a[1], &[n.clone()])?));
    }
    for e in edges.elems()? {
        match e {
            Value::Tuple(t) if t.len() >= 2 => o += &format!("{}->{}[label={}];", id(&t[0])?, id(&t[1])?, fmt(&ev.apply_op(&a[2], &[e.clone()])?)),
            _ => return eval_err(format!("An edge of the graph given to DotDiGraph must be a tuple of at least two elements, but it is:\n{}", fmt(e))),
        }
    }
    o.push('}');
    Ok(mk_str(&o))
}

// ---- CBOR (CBOR.java): RFC 8949, with tags 39 (model value), 258 (set) and 33000 (function) ----
const CBOR_MODEL: u64 = 39;
const CBOR_SET: u64 = 258;
const CBOR_FCN: u64 = 33000;
// the initial byte of a major type and the shortest form of its argument
fn cbor_head(o: &mut Vec<u8>, major: u8, n: u64) {
    let ib = major << 5;
    if n < 24 {
        o.push(ib | n as u8);
    } else if n <= 0xff {
        o.push(ib | 24);
        o.push(n as u8);
    } else if n <= 0xffff {
        o.push(ib | 25);
        o.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= 0xffff_ffff {
        o.push(ib | 26);
        o.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        o.push(ib | 27);
        o.extend_from_slice(&n.to_be_bytes());
    }
}
fn cbor_text(o: &mut Vec<u8>, s: &str) {
    cbor_head(o, 3, s.len() as u64);
    o.extend_from_slice(s.as_bytes());
}
fn cbor_cannot<T>(op: &str, kind: &str, v: &Value) -> R<T> {
    fail(format!("{} cannot encode {}:\n{}", op, kind, crate::pprint::ppr(&fmt(v))))
}
/// The one encoding of a value. Set elements, record fields and function arguments are in the order of
/// their encoded bytes, so the bytes do not depend on the order of strings.
fn cbor_encode(ev: &Evaluator, op: &str, v: &Value, o: &mut Vec<u8>) -> R<()> {
    let each = |xs: &[Value]| -> R<Vec<Vec<u8>>> {
        xs.iter()
            .map(|x| {
                let mut b = vec![];
                cbor_encode(ev, op, x, &mut b)?;
                Ok(b)
            })
            .collect()
    };
    match v {
        Value::Int(n) if *n >= 0 => cbor_head(o, 0, *n as u64),
        Value::Int(n) => cbor_head(o, 1, (-1 - *n) as u64),
        Value::Bool(b) => o.push(if *b { 0xf5 } else { 0xf4 }),
        Value::Str(s) => cbor_text(o, &str_of(*s)),
        Value::Model(m) => {
            cbor_head(o, 6, CBOR_MODEL);
            cbor_text(o, &str_of(*m));
        }
        Value::Tuple(t) => {
            cbor_head(o, 4, t.len() as u64);
            for x in t.iter() {
                cbor_encode(ev, op, x, o)?;
            }
        }
        Value::Record(_) | Value::Fcn(_) => {
            let record = matches!(v, Value::Record(_));
            let (keys, vals) = (each(&domain_elems(v)?)?, fcn_values(v)?);
            let mut order: Vec<usize> = (0..keys.len()).collect();
            order.sort_by(|i, j| keys[*i].cmp(&keys[*j]));
            if record {
                cbor_head(o, 5, keys.len() as u64);
            } else {
                cbor_head(o, 6, CBOR_FCN);
                cbor_head(o, 4, keys.len() as u64);
            }
            for i in order {
                if !record {
                    cbor_head(o, 4, 2);
                }
                o.extend_from_slice(&keys[i]);
                cbor_encode(ev, op, &vals[i], o)?;
            }
        }
        Value::LazyFcn(lf) => match lf.force(ev)? {
            Value::LazyFcn(_) => return cbor_cannot(op, "a function with the infinite domain", &Value::Set(lf.domain(ev)?)),
            f => cbor_encode(ev, op, &f, o)?,
        },
        Value::Set(s) if s.enumerable() => {
            let mut items = each(s.elems()?)?;
            items.sort();
            cbor_head(o, 6, CBOR_SET);
            cbor_head(o, 4, items.len() as u64);
            for b in items {
                o.extend_from_slice(&b);
            }
        }
        // Nat, Int, STRING and Seq(S) are not sets to TLC's override, which names their kind
        Value::Set(s) if matches!(s.k, SetK::Inf(_) | SetK::Seq(_)) => return cbor_cannot(op, "a special set constant", v),
        Value::Set(_) => return cbor_cannot(op, "an infinite set", v),
        _ => return cbor_cannot(op, "the value", v),
    }
    Ok(())
}
/// Reads one data item. It accepts what `cbor_encode` writes, and also arguments wider than necessary,
/// elements and keys in any order and keys that are not strings; everything else is an error that
/// names the offset of the item, in TLC's words.
struct Cbor<'a> {
    b: &'a [u8],
    prefix: &'a str,
    pos: usize,
    /// the bytes that the unread items of the enclosing arrays and maps need, at one byte an item
    owed: usize,
}
impl Cbor<'_> {
    fn err<T>(&self, at: usize, problem: &str) -> R<T> {
        fail(format!("{}: {} at byte {}.", self.prefix, problem, at))
    }
    fn truncated<T>(&self, at: usize) -> R<T> {
        self.err(at, "the input ends inside a CBOR data item")
    }
    fn not_well_formed<T>(&self, at: usize) -> R<T> {
        self.err(at, &format!("the initial byte 0x{:02x} is not well-formed", self.b[at]))
    }
    fn document(&mut self) -> R<Value> {
        let v = self.item()?;
        if self.pos != self.b.len() {
            return self.err(self.pos, "there are bytes after the first CBOR data item");
        }
        Ok(v)
    }
    fn initial(&mut self) -> R<u8> {
        if self.pos == self.b.len() {
            return self.truncated(self.pos);
        }
        self.pos += 1;
        Ok(self.b[self.pos - 1])
    }
    fn argument(&mut self, start: usize, major: u8, ai: u8) -> R<u64> {
        if ai < 24 {
            return Ok(ai as u64);
        }
        if ai == 31 && (2..=5).contains(&major) {
            return self.err(start, "indefinite-length items are not supported");
        }
        if ai > 27 {
            return self.not_well_formed(start);
        }
        let size = 1usize << (ai - 24);
        if self.b.len() - self.pos < size {
            return self.truncated(start);
        }
        let mut arg = 0u64;
        for _ in 0..size {
            arg = arg << 8 | self.b[self.pos] as u64;
            self.pos += 1;
        }
        Ok(arg)
    }
    // checked before anything is allocated: the items cannot outnumber the bytes that are left for them
    fn count(&self, start: usize, n: u64, min_bytes: usize) -> R<usize> {
        // (Java's division: an empty map still fits where the bytes owed are one more than those left)
        let left = (self.b.len() - self.pos) as i64 - self.owed as i64;
        if n > i64::MAX as u64 || n as i64 > left / min_bytes as i64 {
            return self.truncated(start);
        }
        Ok(n as usize)
    }
    fn member(&mut self) -> R<Value> {
        self.owed -= 1;
        self.item()
    }
    fn items(&mut self, n: usize) -> R<Vec<Value>> {
        self.owed += n;
        (0..n).map(|_| self.member()).collect()
    }
    fn text(&mut self, start: usize, len: u64) -> R<String> {
        let n = self.count(start, len, 1)?;
        match std::str::from_utf8(&self.b[self.pos..self.pos + n]) {
            Ok(s) => {
                self.pos += n;
                Ok(s.to_string())
            }
            Err(_) => self.err(start, "a text string is not valid UTF-8"),
        }
    }
    // the length of the array that must follow the tag at start
    fn array_head(&mut self, start: usize, complaint: &str) -> R<usize> {
        let at = self.pos;
        let ib = self.initial()?;
        if ib >> 5 != 4 {
            return self.err(start, complaint);
        }
        let arg = self.argument(at, 4, ib & 0x1f)?;
        self.count(at, arg, 1)
    }
    fn item(&mut self) -> R<Value> {
        crate::eval::check_stack()?;
        let start = self.pos;
        let ib = self.initial()?;
        let (major, ai) = (ib >> 5, ib & 0x1f);
        if major == 7 {
            return match ai {
                20 => Ok(Value::Bool(false)),
                21 => Ok(Value::Bool(true)),
                22 => self.err(start, "null has no TLA+ counterpart"),
                23 => self.err(start, "undefined has no TLA+ counterpart"),
                25..=27 => self.err(start, "TLC cannot represent a floating-point number"),
                28..=31 => self.not_well_formed(start),
                _ => self.err(start, "a CBOR simple value has no TLA+ counterpart"),
            };
        }
        let arg = self.argument(start, major, ai)?;
        match major {
            0 | 1 => {
                if arg > i32::MAX as u64 {
                    let n = if major == 1 { -1 - arg as i128 } else { arg as i128 };
                    return self.err(start, &format!("the integer {} is outside TLC's range -2147483648..2147483647", n));
                }
                Ok(Value::Int(if major == 1 { -1 - arg as i64 } else { arg as i64 }))
            }
            2 => self.err(start, "a byte string has no TLA+ counterpart"),
            3 => Ok(mk_str(&self.text(start, arg)?)),
            4 => {
                let n = self.count(start, arg, 1)?;
                Ok(tuple_of(self.items(n)?))
            }
            5 => {
                let n = self.count(start, arg, 2)?;
                let (mut keys, mut vals) = (Vec::with_capacity(n), Vec::with_capacity(n));
                self.owed += 2 * n;
                for _ in 0..n {
                    keys.push(self.member()?);
                    vals.push(self.member()?);
                }
                self.function(start, keys, vals)
            }
            _ => self.tagged(start, arg),
        }
    }
    fn tagged(&mut self, start: usize, tag: u64) -> R<Value> {
        match tag {
            CBOR_MODEL => {
                let at = self.pos;
                let ib = self.initial()?;
                if ib >> 5 != 3 {
                    return self.err(start, "tag 39 must enclose a text string");
                }
                let len = self.argument(at, 3, ib & 0x1f)?;
                let name = self.text(at, len)?;
                // a model value is never made here: it must be one of the model's
                if !is_model_value(&name) {
                    return fail(format!(
                        "{}: the model value {} is not defined in the model at byte {}. Declare it in the .cfg or create it with TLCExt!TLCModelValue(\"{}\").",
                        self.prefix, name, start, name
                    ));
                }
                Ok(Value::Model(str_id(&name)))
            }
            CBOR_SET => {
                let n = self.array_head(start, "tag 258 must enclose an array")?;
                let elems = self.items(n)?;
                let order = self.distinct(start, &elems, "element")?;
                Ok(SetV::of(order.into_iter().map(|i| elems[i].clone()).collect()))
            }
            CBOR_FCN => {
                let complaint = "tag 33000 must enclose an array of [key, value] arrays";
                let n = self.array_head(start, complaint)?;
                let (mut keys, mut vals) = (Vec::with_capacity(n), Vec::with_capacity(n));
                self.owed += n;
                for _ in 0..n {
                    self.owed -= 1;
                    if self.array_head(start, complaint)? != 2 {
                        return self.err(start, complaint);
                    }
                    self.owed += 2;
                    keys.push(self.member()?);
                    vals.push(self.member()?);
                }
                self.function(start, keys, vals)
            }
            _ => self.err(start, &format!("tag {} has no TLA+ counterpart", tag)),
        }
    }
    // a sequence, a record or a function, by the domain
    fn function(&self, start: usize, keys: Vec<Value>, vals: Vec<Value>) -> R<Value> {
        let order = self.distinct(start, &keys, "key")?;
        let dom: Vec<Value> = order.iter().map(|i| keys[*i].clone()).collect();
        Ok(make_fcn_owned(dom, order.iter().map(|i| vals[*i].clone()).collect()))
    }
    /// The indices of the items in TLC's order. Two items that are equal as values (01 and 18 01), or
    /// that TLC cannot compare (1 and "a"), are an error. Up to 31 items the comparisons are those of
    /// Java's sort, so that the error names the pair TLC names.
    fn distinct(&self, start: usize, items: &[Value], what: &str) -> R<Vec<usize>> {
        let cmp = |i: &usize, j: &usize| match compare(&items[*i], &items[*j]) {
            Ok(c) => Ok(c),
            Err(_) => {
                let (x, y) = (&items[*i.min(j)], &items[*i.max(j)]);
                self.err(start, &format!("TLC cannot compare the {}s {} and {}", what, crate::pprint::ppr(&fmt(x)), crate::pprint::ppr(&fmt(y))))
            }
        };
        let n = items.len();
        let mut a: Vec<usize> = (0..n).collect();
        if (2..32).contains(&n) {
            // the first run, reversed if it descends, then binary insertion of the rest
            let mut run = 2;
            if cmp(&a[1], &a[0])? == Ordering::Less {
                while run < n && cmp(&a[run], &a[run - 1])? == Ordering::Less {
                    run += 1;
                }
                a[..run].reverse();
            } else {
                while run < n && cmp(&a[run], &a[run - 1])? != Ordering::Less {
                    run += 1;
                }
            }
            for at in run..n {
                let pivot = a[at];
                let (mut left, mut right) = (0, at);
                while left < right {
                    let mid = (left + right) / 2;
                    if cmp(&pivot, &a[mid])? == Ordering::Less {
                        right = mid;
                    } else {
                        left = mid + 1;
                    }
                }
                a.copy_within(left..at, left + 1);
                a[left] = pivot;
            }
        } else {
            try_sort_by(&mut a, cmp)?;
        }
        for k in 1..n {
            if cmp(&a[k - 1], &a[k])? == Ordering::Equal {
                return self.err(start, &format!("the {} {} occurs twice", what, crate::pprint::ppr(&fmt(&items[a[k]]))));
            }
        }
        Ok(a)
    }
}
// FromCBOR's argument: a sequence of integers in 0..255
fn cbor_bytes(ev: &Evaluator, v: &Value) -> R<Vec<u8>> {
    let v = unlazy(ev, v)?;
    let bytes: Option<Vec<u8>> = match &v {
        Value::Tuple(t) => t.iter().map(|x| if let Value::Int(b @ 0..=255) = x { Some(*b as u8) } else { None }).collect(),
        _ => None,
    };
    match bytes {
        Some(b) => Ok(b),
        None => one_arg_err("FromCBOR", "sequence of integers in 0..255", &v),
    }
}

thread_local! {
    /// The TLA+ definitions the overrides replace (`apply_overrides`), for `or_definition`.
    static DEFS: std::cell::RefCell<std::collections::HashMap<(&'static str, &'static str), &'static crate::modules::Def>> = Default::default();
}
/// The operators whose overrides are `or_definition`s.
const FROM_DEFINITION: [(&str, &str); 5] = [
    ("VectorClocks", "IsCausalOrder"),
    ("Bitwise", "^^"),
    ("SequencesExt", "SubSeqs"),
    ("SequencesExt", "IndexFirstSubSeq"),
    ("SequencesExt", "ReplaceSubSeqAt"),
];
pub fn keep_definition(module: &'static str, op: &'static str, d: &'static crate::modules::Def) {
    if FROM_DEFINITION.contains(&(module, op)) {
        DEFS.with(|m| m.borrow_mut().insert((module, op), d));
    }
}
/// Whether `d` is one of the operators `or_definition` computes: its application is a call of a
/// definition in TLC, which counts towards the depth at which the evaluator stops a recursion.
pub fn from_definition(d: &crate::modules::Def) -> bool {
    DEFS.with(|m| m.borrow().values().any(|x| std::ptr::eq(*x, d)))
}

/// An operator that TLC evaluates from its TLA+ definition, computed natively where `f` can: `f`
/// answers `None` for an input it does not handle, and every such input, and every one on which
/// something fails (an argument, an operator argument, a comparison), is given to the definition
/// itself, which then evaluates it from the start. So the value, the error and the expressions
/// TLC lists for it are those of the definition. An argument with an effect (Print) may be
/// evaluated again then, and `f` leaves an operator argument with one to the definition, which may
/// apply it more often than `f` would. The arguments are thunks (`lazy`), forced by `f` in any
/// order. `f` runs one call deeper, as the definition's body does, and near the depth at which the
/// evaluator stops a recursion the definition is evaluated instead.
fn or_definition(ev: &Evaluator, module: &'static str, op: &'static str, a: &[Value], f: impl FnOnce(&Evaluator, &[Value]) -> R<Option<Value>>) -> R<Value> {
    let depth = ev.call_depth.get();
    if depth < 6000 - 16 {
        let mark = ev.trace_stack.borrow().len();
        ev.call_depth.set(depth + 1);
        let r = f(ev, a);
        ev.call_depth.set(depth);
        if let Ok(Some(v)) = r {
            return Ok(v);
        }
        ev.trace_stack.borrow_mut().truncate(mark);
    }
    let d = DEFS.with(|m| m.borrow().get(&(module, op)).copied()).expect("definition of an override");
    ev.apply_body(d, a)
}

/// The elements of a sequence as one kind of value TLC compares without failing: integers, or
/// strings (`kind` 1 or 2; 0 while there is none). Two sequences of one kind compare, and so do
/// sets of them.
fn simple_kind(s: &[Value], kind: &mut u8) -> bool {
    for x in s {
        let k = match x {
            Value::Int(_) => 1,
            Value::Str(_) => 2,
            _ => return false,
        };
        if *kind != 0 && *kind != k {
            return false;
        }
        *kind = k;
    }
    true
}

/// The characters of a string whose length (Len, UTF-16 units) is its number of characters (SubSeq),
/// as for every string without characters outside the Basic Multilingual Plane.
fn bmp_chars(s: StrId) -> Option<Vec<char>> {
    let c: Vec<char> = str_of(s).chars().collect();
    c.iter().all(|x| (*x as u32) < 0x10000).then_some(c)
}

/// A sequence or a string, cut and pasted as Sequences' SubSeq and \o do.
enum Seqish {
    T(Rc<TupleV>),
    S(Vec<char>),
}
impl Seqish {
    fn of(v: &Value) -> Option<Seqish> {
        match v {
            Value::Tuple(t) => Some(Seqish::T(t.clone())),
            Value::Str(s) => bmp_chars(*s).map(Seqish::S),
            _ => None,
        }
    }
    fn len(&self) -> usize {
        match self {
            Seqish::T(t) => t.len(),
            Seqish::S(c) => c.len(),
        }
    }
    /// Positions lo..hi (from 0), as SubSeq(s, lo + 1, hi) gives them.
    fn sub(&self, lo: usize, hi: usize) -> Value {
        match self {
            Seqish::T(t) => tuple_of(if lo < hi { t[lo..hi].to_vec() } else { vec![] }),
            Seqish::S(c) => mk_str(&if lo < hi { c[lo..hi].iter().collect::<String>() } else { String::new() }),
        }
    }
}

/// The vector clock of IsCausalOrder: a function from nodes (all integers or all strings: kind 1 or
/// 2, 0 for none) to integers, as its kind and (key, value) sorted by key.
type Clock = (u8, Vec<(i64, i64)>);
fn vector_clock(v: &Value) -> Option<Clock> {
    if !is_fcn(v) {
        return None;
    }
    let (dom, vals) = (domain_elems(v).ok()?, fcn_values(v).ok()?);
    let mut kind = 0u8;
    let mut out = Vec::with_capacity(vals.len());
    for (d, x) in dom.iter().zip(vals.iter()) {
        let (k, key) = match d {
            Value::Int(i) => (1, *i),
            Value::Str(s) => (2, s.0 as i64),
            _ => return None,
        };
        if kind != 0 && kind != k {
            return None;
        }
        kind = k;
        match x {
            Value::Int(n) => out.push((key, *n)),
            _ => return None,
        }
    }
    out.sort_unstable();
    Some((kind, out))
}

pub fn overrides() -> Vec<Ov> {
    let mut v: Vec<Ov> = vec![];
    // FoldBag(op, base, bag): op(accumulator, element), once per copy, elements in normalized domain order.
    v.push(("BagsExt", "FoldBag", 0b1, false, |ev, a| {
        let bag = unlazy(ev, &a[2])?;
        if !is_fcn(&bag) {
            return arg_err(2, "FoldBag", "bag", &bag);
        }
        let (dom, vals) = (domain_elems(&bag)?, fcn_values(&bag)?);
        let mut acc = a[1].clone();
        for i in 0..dom.len() {
            let n = match &vals[i] {
                Value::Int(n) if *n > 0 => *n,
                x => return fail(format!("Applying FoldBag to the following value,\nwhich is not an element of Nat:\n{} (in: {}:>{})", fmt(x), fmt(&dom[i]), fmt(x))),
            };
            for _ in 0..n {
                acc = ev.apply_op(&a[0], &[acc, dom[i].clone()])?;
            }
        }
        Ok(acc)
    }));
    v.push(("SequencesExt", "LongestCommonPrefix", 0, false, |_, a| {
        let s = match &a[0] {
            Value::Set(s) => s,
            x => return one_arg_err("LongestCommonPrefix", "non-empty set", x),
        };
        let e = s.elems()?;
        if e.is_empty() {
            return one_arg_err("LongestCommonPrefix", "non-empty set", &a[0]);
        }
        if let Value::Str(first) = &e[0] {
            let mut prefix: Vec<char> = str_of(*first).chars().collect();
            for o in e {
                let os: Vec<char> = match o {
                    Value::Str(x) => str_of(*x).chars().collect(),
                    _ => return one_arg_err("LongestCommonPrefix", "sequence", &a[0]),
                };
                let mut n = 0;
                while n < prefix.len() && n < os.len() && prefix[n] == os[n] {
                    n += 1;
                }
                prefix.truncate(n);
            }
            return Ok(mk_str(&prefix.into_iter().collect::<String>()));
        }
        let first = match &e[0] {
            Value::Tuple(t) => t,
            _ => return one_arg_err("LongestCommonPrefix", "sequence", &a[0]),
        };
        let mut upper = first.len();
        for o in e {
            let t = match o {
                Value::Tuple(t) => t,
                _ => return one_arg_err("LongestCommonPrefix", "sequence", &a[0]),
            };
            let mut n = 0;
            while n < upper && n < t.len() && val_eq(&first[n], &t[n])? {
                n += 1;
            }
            upper = n;
        }
        Ok(tuple_of(first[..upper].to_vec()))
    }));
    v.push(("SequencesExt", "SelectInSeq", 0b10, false, |ev, a| select_in(ev, a, "SelectInSeq", false, false)));
    v.push(("SequencesExt", "SelectInSubSeq", 0b1000, false, |ev, a| select_in(ev, a, "SelectInSubSeq", false, true)));
    v.push(("SequencesExt", "SelectLastInSeq", 0b10, false, |ev, a| select_in(ev, a, "SelectLastInSeq", true, false)));
    v.push(("SequencesExt", "SelectLastInSubSeq", 0b1000, false, |ev, a| select_in(ev, a, "SelectLastInSubSeq", true, true)));
    v.push(("SequencesExt", "RemoveFirstMatch", 0b10, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let s = match &v0 {
            Value::Tuple(t) => t,
            x => return arg_err(0, "RemoveFirstMatch", "sequence", x),
        };
        for i in 0..s.len() {
            if expect_bool(ev.apply_op(&a[1], std::slice::from_ref(&s[i]))?, 1, "RemoveFirstMatch", "boolean-valued function", &a[1])? {
                let mut out = s.to_vec();
                out.remove(i);
                return Ok(tuple_of(out));
            }
        }
        Ok(v0)
    }));
    v.push(("SequencesExt", "Suffixes", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let s = match &v0 {
            Value::Tuple(t) => t,
            x => return one_arg_err("Suffixes", "sequence", x),
        };
        let mut out = vec![empty_tuple()];
        for i in (0..s.len()).rev() {
            out.push(Value::Tuple(TupleV::rc(s[i..].to_vec())));
        }
        mk_set(out)
    }));
    v.push(("SequencesExt", "AllSubSeqs", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let s = match &v0 {
            Value::Tuple(t) => t,
            x => return one_arg_err("AllSubSeqs", "sequence", x),
        };
        if s.len() > 26 {
            return fail(format!("Attempted to enumerate AllSubSeqs of a sequence with {} elements; this is too large.", s.len()));
        }
        let mut out = vec![];
        for m in 0..(1u32 << s.len()) {
            out.push(tuple_of(s.iter().enumerate().filter(|(j, _)| m & (1 << j) != 0).map(|(_, x)| x.clone()).collect()));
        }
        mk_set(out)
    }));
    // ReplaceFirstSubSeq(r, s, t): replace the first occurrence of the subsequence s in t by r.
    // anabasis: only validate/force r when s is actually found in t, matching TLC's TLA+ fallback (#157).
    v.push(("SequencesExt", "ReplaceFirstSubSeq", 0, false, |ev, a| {
        if let (Value::Str(r), Value::Str(s), Value::Str(t)) = (&a[0], &a[1], &a[2]) {
            let (r, s, t) = (str_of(*r), str_of(*s), str_of(*t));
            if s.is_empty() {
                return Ok(mk_str(&format!("{}{}", r, t)));
            }
            return Ok(match t.find(&*s) {
                None => a[2].clone(),
                Some(i) => mk_str(&format!("{}{}{}", &t[..i], r, &t[i + s.len()..])),
            });
        }
        let (v1, v2) = (unlazy(ev, &a[1])?, unlazy(ev, &a[2])?);
        let (ss, ts) = (general(seq(&v1, "ReplaceFirstSubSeq", 1))?, general(seq(&v2, "ReplaceFirstSubSeq", 2))?);
        match sub_seq_index(ss, ts, 0)? {
            None => Ok(v2),
            Some(i) => {
                let v0 = unlazy(ev, &a[0])?;
                let rs = seq(&v0, "ReplaceFirstSubSeq", 0)?;
                let mut out = ts[..i].to_vec();
                out.extend_from_slice(rs);
                out.extend_from_slice(&ts[i + ss.len()..]);
                Ok(tuple_of(out))
            }
        }
    }));
    // ReplaceAllSubSeqs(r, s, t): replace all (non-overlapping, leftmost first) occurrences of s in t by r.
    v.push(("SequencesExt", "ReplaceAllSubSeqs", 0, false, |_, a| {
        if let (Value::Str(r), Value::Str(s), Value::Str(t)) = (&a[0], &a[1], &a[2]) {
            let (r, s, t) = (str_of(*r), str_of(*s), str_of(*t));
            if s.is_empty() {
                let parts: Vec<String> = t.chars().map(|c| c.to_string()).collect();
                return Ok(mk_str(&format!("{}{}", r, parts.join(&r))));
            }
            return Ok(mk_str(&t.replace(&*s, &r)));
        }
        let (rs, ss, ts) = (general(seq(&a[0], "ReplaceAllSubSeqs", 0))?, general(seq(&a[1], "ReplaceAllSubSeqs", 1))?, general(seq(&a[2], "ReplaceAllSubSeqs", 2))?);
        if val_eq(&a[1], &a[2])? {
            return Ok(a[0].clone());
        }
        if val_eq(&a[0], &a[1])? {
            return Ok(a[2].clone());
        }
        let mut out: Vec<Value> = vec![];
        if ss.is_empty() {
            for x in ts.iter() {
                out.extend_from_slice(rs);
                out.push(x.clone());
            }
            return Ok(tuple_of(out));
        }
        let (mut i, mut hit) = (0, false);
        while i < ts.len() {
            if sub_seq_index(ss, ts, i)? == Some(i) {
                out.extend_from_slice(rs);
                i += ss.len();
                hit = true;
            } else {
                out.push(ts[i].clone());
                i += 1;
            }
        }
        Ok(if hit { tuple_of(out) } else { a[2].clone() })
    }));
    v.push(("Combinatorics", "choose", 0, false, |_, a| {
        let n = match &a[0] {
            Value::Int(n) if *n >= 0 => *n,
            x => return arg_err(0, "choose", "natural number", x),
        };
        let k = match &a[1] {
            Value::Int(k) if *k >= 0 => *k,
            x => return arg_err(1, "choose", "natural number", x),
        };
        if k == 0 || k == n {
            return Ok(Value::Int(1));
        }
        if k == 1 || k == n - 1 {
            return Ok(Value::Int(n));
        }
        if n == 0 || k > n {
            return Ok(Value::Int(0));
        }
        let mut r: u128 = 1;
        let mut j = n as u128;
        // anabasis: exit as soon as intermediate r exceeds i32::MAX so huge (n, k) fails immediately (#157).
        for i in 1..=(k.min(n - k) as u128) {
            r = r.saturating_mul(j) / i;
            if r > 2147483647 {
                return fail(format!("Overflow when computing {}choose{}", n, k));
            }
            j -= 1;
        }
        Ok(Value::Int(r as i64))
    }));
    // Flips only the bits below the highest set bit (the TLA+ definition has no word size to work with).
    v.push(("Bitwise", "Not", 0, false, |_, a| {
        let x = general(int(&a[0], "Not", 0))? as i32;
        let sh = (x.leading_zeros() as i32 - 1) & 31; // JS shift counts are taken modulo 32
        Ok(Value::Int((!x & (2147483647i32 >> sh)) as i64))
    }));
    v.push(("Bitwise", "shiftR", 0, false, |_, a| {
        let x = general(int(&a[0], "shiftR", 0))? as i32 as u32;
        let n = (general(int(&a[1], "shiftR", 1))? as u32) & 31;
        Ok(Value::Int((x >> n) as i32 as i64))
    }));
    v.push(("DyadicRationals", "Reduce", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let p = match &v0 {
            Value::Record(r) => r,
            x => return one_arg_err("Half", "record", x),
        };
        let get = |n: &str| -> R<i64> {
            match p.get(str_id(n)) {
                Some(v) => int(v, "Reduce", 0),
                None => fail("The first argument of Reduce should be an integer, but instead it is:\n<undefined>".into()),
            }
        };
        let (num, den) = (get("num")?, get("den")?);
        let (mut x, mut y) = (num.abs(), den.abs());
        while y != 0 {
            let t = x % y;
            x = y;
            y = t;
        }
        if x == 1 {
            return Ok(v0);
        }
        if x == 0 {
            return fail("The second argument of \\div is 0.".into());
        }
        // anabasis: Apache Commons Math ArithmeticUtils.gcd(int, int) throws when gcd == 2^31 (#157).
        if x > i32::MAX as i64 {
            return fail(format!("overflow: gcd({}, {}) is 2^31", num, den));
        }
        Ok(make_record(&js_names(&["den", "num"]), vec![Value::Int(den / x), Value::Int(num / x)]))
    }));
    // TRUE iff the chi-square goodness-of-fit test does NOT reject, at significance alpha, that `actual` follows `expected`.
    v.push(("Statistics", "ChiSquare", 0, false, |_, a| {
        if !is_fcn(&a[0]) {
            return arg_err(0, "ChiSquare", "function", &a[0]);
        }
        if !is_fcn(&a[1]) {
            return arg_err(1, "ChiSquare", "function", &a[1]);
        }
        let alpha_s = match &a[2] {
            Value::Str(s) => str_of(*s),
            x => return arg_err(2, "ChiSquare", "StringValue representing a double in (0, .5]", x),
        };
        let mut exp = vec![];
        for x in fcn_values(&a[0])? {
            exp.push(int(x, "ChiSquare", 0)? as f64);
        }
        let mut act = vec![];
        for x in fcn_values(&a[1])? {
            act.push(int(x, "ChiSquare", 1)? as f64);
        }
        let alpha: f64 = alpha_s.trim().parse().unwrap_or(f64::NAN);
        if !(alpha > 0.0 && alpha <= 0.5) {
            return eval_err(format!("out of bounds significance level ({}), must be between 0 and 0.5", alpha_s));
        }
        if exp.len() < 2 {
            return eval_err(format!("{} is smaller than the minimum (2)", exp.len()));
        }
        if exp.len() != act.len() {
            return eval_err(format!("{} != {}", exp.len(), act.len()));
        }
        for e in &exp {
            if *e <= 0.0 {
                return eval_err(format!("element is not strictly positive: {}", e));
            }
        }
        for o in &act {
            if *o < 0.0 {
                return eval_err(format!("element is negative: {}", o));
            }
        }
        let (sum_e, sum_o): (f64, f64) = (exp.iter().sum(), act.iter().sum());
        let rescale = (sum_e - sum_o).abs() > 10e-6;
        let ratio = if rescale { sum_o / sum_e } else { 1.0 };
        let mut chi = 0.0;
        for i in 0..exp.len() {
            let e = if rescale { ratio * exp[i] } else { exp[i] };
            let dev = act[i] - e;
            chi += dev * dev / e;
        }
        let p = 1.0 - regularized_gamma_p((exp.len() as f64 - 1.0) / 2.0, chi / 2.0);
        Ok(Value::Bool(!(p < alpha)))
    }));
    v.push(("Graphs", "SimplePath", 0, false, |ev, a| simple_path(ev, "graph", tuple_edge, Mode::Forward, &a[0])));
    v.push(("Graphs", "AreConnectedIn", 0, false, |ev, a| are_connected_in(ev, "graph", tuple_edge, Mode::Forward, &a[0], &a[1], &a[2])));
    v.push(("Graphs", "IsStronglyConnected", 0, false, |ev, a| {
        let g = to_graph(ev, "IsStronglyConnected", 0, "graph", &a[0])?;
        let nodes = g.nodes.elems()?;
        if nodes.is_empty() {
            return Ok(Value::Bool(true));
        }
        let all = |mode| -> R<bool> { Ok(reachable(0, &adjacency(ev, &g, tuple_edge, mode)?).iter().all(|&b| b)) };
        Ok(Value::Bool(all(Mode::Forward)? && all(Mode::Transpose)?))
    }));
    v.push(("UndirectedGraphs", "SimplePath", 0, false, |ev, a| simple_path(ev, "undirected graph", pair_edge, Mode::Symmetric, &a[0])));
    v.push(("UndirectedGraphs", "AreConnectedIn", 0, false, |ev, a| are_connected_in(ev, "undirected graph", pair_edge, Mode::Symmetric, &a[0], &a[1], &a[2])));
    v.push(("UndirectedGraphs", "ConnectedComponents", 0, false, |ev, a| {
        let g = to_graph(ev, "ConnectedComponents", 0, "undirected graph", &a[0])?;
        let nodes = g.nodes.elems()?;
        let mut parent: Vec<usize> = (0..nodes.len()).collect();
        fn find(parent: &mut [usize], mut k: usize) -> usize {
            let mut root = k;
            while parent[root] != root {
                root = parent[root];
            }
            while k != root {
                let next = parent[k];
                parent[k] = root;
                k = next;
            }
            root
        }
        for e in &g.edges {
            if let Some(((i0, _), (i1, _))) = g.ends(ev, pair_edge, e)? {
                let (x, y) = (find(&mut parent, i0), find(&mut parent, i1));
                if x != y {
                    parent[y] = x;
                }
            }
        }
        let mut comps: Vec<(usize, Vec<Value>)> = vec![];
        for (i, n) in nodes.iter().enumerate() {
            let rep = find(&mut parent, i);
            match comps.iter_mut().find(|c| c.0 == rep) {
                Some(c) => c.1.push(n.clone()),
                None => comps.push((rep, vec![n.clone()])),
            }
        }
        mk_set(comps.into_iter().map(|c| SetV::of(c.1)).collect())
    }));
    v.push(("Json", "ToJson", 0, false, |ev, a| Ok(mk_str(&to_json(ev, &a[0])?))));
    v.push(("Json", "ToJsonArray", 0, false, |ev, a| {
        let v = unlazy(ev, &a[0])?;
        match &v {
            Value::Tuple(_) | Value::Record(_) | Value::Fcn(_) => Ok(mk_str(&to_json(ev, &v)?)),
            Value::Set(s) if s.enumerable() => Ok(mk_str(&to_json(ev, &v)?)),
            _ => json_unsupported(&v),
        }
    }));
    v.push(("Json", "ToJsonObject", 0, false, |ev, a| {
        let v = unlazy(ev, &a[0])?;
        match &v {
            // TLC prints a tuple *literal* as {"0":..,"1":..} here but a function with domain 1..n as an array; the two
            // are the same value, so the array form is used for every non-empty sequence.
            Value::Tuple(t) => {
                if t.is_empty() {
                    Ok(mk_str("{}"))
                } else {
                    Ok(mk_str(&to_json(ev, &v)?))
                }
            }
            Value::Record(_) | Value::Fcn(_) => Ok(mk_str(&to_json(ev, &v)?)),
            _ => json_unsupported(&v),
        }
    }));
    v.push(("Json", "JsonSerialize", 0, false, |ev, a| {
        let path = general(string(&a[0], "JsonSerialize", 0))?;
        if !matches!(a[1], Value::Tuple(_) | Value::Record(_)) {
            return arg_err(1, "JsonSerialize", "sequence or record", &a[1]);
        }
        let text = to_json(ev, &a[1])?;
        ev.host.borrow().make_parent(&path);
        host_write(ev.host.borrow().write_file(&path, text.as_bytes()))?;
        Ok(Value::Bool(true))
    }));
    v.push(("Json", "ndJsonSerialize", 0, false, |ev, a| {
        let path = general(string(&a[0], "ndJsonSerialize", 0))?;
        let t = match &a[1] {
            Value::Tuple(t) => t,
            x => return arg_err(1, "ndJsonSerialize", "sequence", x),
        };
        let mut text = String::new();
        for x in t.iter() {
            text += &to_json(ev, x)?;
            text.push('\n');
        }
        ev.host.borrow().make_parent(&path);
        host_write(ev.host.borrow().write_file(&path, text.as_bytes()))?;
        Ok(Value::Bool(true))
    }));
    // Appends the record's values (and, if `headers`, first its field names) joined by `delim`.
    v.push(("CSV", "CSVWriteRecord", 0, false, |ev, a| {
        let rec = match &a[0] {
            Value::Record(r) => r,
            x => return one_arg_err("CSVWriteRecord", "record", x),
        };
        let delim = string(&a[1], "CSVWriteRecord", 1)?;
        let path = string(&a[3], "CSVWriteRecord", 3)?;
        let headers = match &a[2] {
            Value::Bool(b) => *b,
            x => return general(arg_err(2, "CSVWriteRecord", "boolean", x)),
        };
        let mut text = String::new();
        if headers {
            text += &rec.names.iter().map(|n| str_of(*n).to_string()).collect::<Vec<_>>().join(&delim);
            text.push('\n');
        }
        text += &rec.vals.iter().map(fmt).collect::<Vec<_>>().join(&delim);
        text.push('\n');
        csv_append(
            ev,
            "public static tlc2.value.impl.Value tlc2.overrides.CSV.writeRecord(tlc2.value.impl.Value,tlc2.value.impl.StringValue,tlc2.value.impl.BoolValue,tlc2.value.impl.StringValue) throws java.io.IOException",
            &path,
            &text,
        )?;
        Ok(Value::Bool(true))
    }));
    // Appends String.format(template, values printed as TLA+ values) as one line.
    v.push(("CSV", "CSVWrite", 0, false, |ev, a| {
        let template = string(&a[0], "CSVWrite", 0)?;
        let path = string(&a[2], "CSVWrite", 2)?;
        let t = match &a[1] {
            Value::Tuple(t) => t,
            x => return one_arg_err("CSVWrite", "sequence", x),
        };
        let method = "public static tlc2.value.impl.Value tlc2.overrides.CSV.write(tlc2.value.impl.StringValue,tlc2.value.impl.Value,tlc2.value.impl.StringValue) throws java.io.IOException";
        let text = java_format_in(method, &template, &t.iter().map(fmt).collect::<Vec<_>>())? + "\n";
        csv_append(ev, method, &path, &text)?;
        Ok(Value::Bool(true))
    }));
    v.push(("CSV", "CSVRead", 0, false, |ev, a| {
        let cols = match &a[0] {
            Value::Tuple(t) => t,
            x => return one_arg_err("CSVRead", "sequence", x),
        };
        let mut names: Vec<Value> = vec![];
        for (i, n) in cols.iter().enumerate() {
            match n {
                Value::Str(_) => names.push(n.clone()),
                _ => return fail(format!("Column name {} of CSVRead should be a string, but instead it is:\n{}", i + 1, fmt(n))),
            }
        }
        let delim = string(&a[1], "CSVRead", 1)?;
        let path = string(&a[2], "CSVRead", 2)?;
        if !ev.host.borrow().exists(&path) {
            return Ok(empty_tuple());
        }
        let mut rows = vec![];
        for line in split_lines(&read_text(ev, &path)?) {
            // Java's String.split: the delimiter is a regex (literal delimiters are what specs use); trailing
            // empty strings are removed
            let mut cells: Vec<&str> = line.split(&*delim).collect();
            while cells.len() > 1 && cells.last().map_or(false, |c| c.is_empty()) {
                cells.pop();
            }
            for c in &cells {
                str_id(c);
            }
            // surplus fields are ignored; a short line yields a record without the trailing columns
            let pairs: Vec<(Value, Value)> = names.iter().take(cells.len()).cloned().zip(cells.iter().map(|c| mk_str(c))).collect();
            rows.push(make_fcn_from_pairs(pairs)?);
        }
        Ok(tuple_of(rows))
    }));
    v.push(("GraphViz", "DotDiGraph", 0b110, false, |ev, a| dot_digraph(ev, a)));
    // CBOR: ToCBOR and FromCBOR in memory, CBORSerialize and CBORDeserialize through a file.
    v.push(("CBOR", "ToCBOR", 0, false, |ev, a| {
        let mut o = vec![];
        cbor_encode(ev, "ToCBOR", &a[0], &mut o)?;
        Ok(tuple_of(o.into_iter().map(|b| Value::Int(b as i64)).collect()))
    }));
    v.push(("CBOR", "FromCBOR", 0, false, |ev, a| {
        let b = cbor_bytes(ev, &a[0])?;
        Cbor { b: &b, prefix: "FromCBOR", pos: 0, owed: 0 }.document()
    }));
    v.push(("CBOR", "CBORSerialize", 0, false, |ev, a| {
        if worker_impure("CBORSerialize") {
            return impure_err();
        }
        let path = string(&a[0], "CBORSerialize", 0)?;
        // the whole value is encoded first: one that cannot be leaves the file as it was
        let mut o = vec![];
        cbor_encode(ev, "CBORSerialize", &a[1], &mut o)?;
        ev.host.borrow().make_parent(&path);
        match ev.host.borrow().write_file(&path, &o) {
            Ok(()) => Ok(Value::Bool(true)),
            Err(e) => fail(format!("CBORSerialize could not write {}: {}.", path, e)),
        }
    }));
    v.push(("CBOR", "CBORDeserialize", 0, false, |ev, a| {
        if worker_impure("CBORDeserialize") {
            return impure_err();
        }
        let path = match &a[0] {
            Value::Str(s) => str_of(*s),
            v => return one_arg_err("CBORDeserialize", "string", v),
        };
        let h = ev.host.borrow().clone();
        if !h.exists(&path) {
            return fail(format!("CBORDeserialize could not read {}: the file does not exist.", path));
        }
        match h.read_file(&path) {
            Ok(b) => Cbor { b: &b, prefix: &format!("CBORDeserialize could not read {}", path), pos: 0, owed: 0 }.document(),
            Err(e) => fail(format!("CBORDeserialize could not read {}: {}.", path, e)),
        }
    }));
    // TLC lays the graph out with a library; there is nothing here that computes the same positions.
    v.push(("SVG", "NodesOfDirectedMultiGraph", 0, false, |_, _| {
        fail("SVG!NodesOfDirectedMultiGraph is not supported: TLC computes the positions with the graph layout library of its Java override.".into())
    }));
    // SVG (tlc2.overrides.SVG): an element as text, and two points computed in floating point.
    v.push(("SVG", "SVGElemToString", 0, false, |ev, a| svg_elem(ev, &a[0])));
    v.push(("SVG", "NodeOfRingNetwork", 0, false, |_, a| {
        let n: Vec<f64> = (0..5).map(|i| general(int(&a[i], "NodeOfRingNetwork", i)).map(|x| x as i32 as f64)).collect::<R<_>>()?;
        let angle = (2.0 * std::f64::consts::PI / n[4]) * n[3];
        Ok(svg_point((n[0] + n[2] * angle.cos()) as i32, (n[1] + n[2] * angle.sin()) as i32))
    }));
    v.push(("SVG", "PointOnLine", 0, false, |ev, a| {
        let coord = |i: usize, f: &str| match unlazy(ev, &a[i])? {
            Value::Record(r) => match r.get(str_id(f)) {
                Some(Value::Int(x)) => Ok(*x as i32),
                _ => general(arg_err(i, "PointOnLine", "record with the integer fields x and y", &a[i])),
            },
            _ => general(arg_err(i, "PointOnLine", "record with the integer fields x and y", &a[i])),
        };
        let seg = int(&a[2], "PointOnLine", 2)? as i32 as f64;
        let on = |f: &str| -> R<i32> {
            let (from, to) = (coord(0, f)?, coord(1, f)?);
            Ok((from as f64 + to.wrapping_sub(from) as f64 / seg) as i32)
        };
        Ok(svg_point(on("x")?, on("y")?))
    }));
    v.push(("CSV", "CSVRecords", 0, false, |ev, a| {
        let path = string(&a[0], "CSVRecords", 0)?;
        if !ev.host.borrow().exists(&path) {
            return Ok(Value::Int(0));
        }
        Ok(Value::Int(split_lines(&read_text(ev, &path)?).len() as i64))
    }));
    // TLC's binary value format, in a gzip file when the last argument is TRUE.
    v.push(("IOUtils", "IOSerialize", 0, false, |ev, a| {
        let path = string(&a[1], "IOSerialize", 1)?;
        let mut bytes = encode_value(ev, &a[0])?;
        if !matches!(a[2], Value::Bool(false)) {
            bytes = gzip(&bytes);
        }
        // (a java.io.FileOutputStream: the directory is not made)
        crate::intern::note_effect();
        if let Err(e) = ev.host.borrow().write_file(&path, &bytes) {
            return java_err("public static final tlc2.value.IValue tlc2.overrides.IOUtils.ioSerialize(tlc2.value.IValue,tlc2.value.impl.StringValue,tlc2.value.impl.BoolValue) throws java.io.IOException", &e);
        }
        Ok(Value::Bool(true))
    }));
    v.push(("IOUtils", "IODeserialize", 0, false, |ev, a| {
        let path = string(&a[0], "IODeserialize", 0)?;
        let h = ev.host.borrow().clone();
        if !h.exists(&path) {
            return eval_err(format!("{} (No such file or directory)", path));
        }
        let mut bytes = match h.read_file(&path) {
            Ok(b) => b,
            Err(e) => return eval_err(e),
        };
        if !matches!(a[1], Value::Bool(false)) {
            bytes = gunzip(&bytes).or_else(|e| eval_err(format!("IODeserialize: {}: {}", path, e)))?;
        }
        Dec { b: &bytes, p: 0, handles: vec![] }.r()
    }));
    // Serialize(value, dest, options) / Deserialize(src, options): only the plain-text format is implemented (as in TLC).
    v.push(("IOUtils", "Serialize", 0, false, |ev, a| {
        let opts = match &a[2] {
            Value::Record(r) if matches!(r.get(str_id("format")), Some(Value::Str(s)) if &*str_of(*s) == "TXT") => r,
            _ => return eval_err("Serialize: only [format |-> \"TXT\", charset |-> ..., openOptions |-> ...] is supported.".into()),
        };
        let (oo, cs) = (opts.get(str_id("openOptions")), opts.get(str_id("charset")));
        let bad_params = || Ok(exec_result(1, "", "Serialize error invalid parameters: payload and file must be strings, charset a string and openOptions a sequence of strings"));
        let (payload, file) = match (&a[0], &a[1]) {
            (Value::Str(p), Value::Str(f)) => (str_of(*p), str_of(*f)),
            _ => return bad_params(),
        };
        let o: Vec<String> = match (oo, cs) {
            (Some(Value::Tuple(t)), Some(Value::Str(_))) if t.iter().all(|x| matches!(x, Value::Str(_))) => t.iter().map(|x| if let Value::Str(s) = x { str_of(*s).to_string() } else { String::new() }).collect(),
            _ => return bad_params(),
        };
        let h = ev.host.borrow().clone();
        let run = || -> Result<(), String> {
            const KNOWN: [&str; 10] = ["READ", "WRITE", "APPEND", "TRUNCATE_EXISTING", "CREATE", "CREATE_NEW", "DELETE_ON_CLOSE", "SPARSE", "SYNC", "DSYNC"];
            if let Some(bad) = o.iter().find(|x| !KNOWN.contains(&x.as_str())) {
                return Err(format!("java.lang.IllegalArgumentException: No enum constant java.nio.file.StandardOpenOption.{}", bad));
            }
            let exists = h.exists(&file);
            let has = |x: &str| o.iter().any(|y| y == x);
            if has("CREATE_NEW") && exists {
                return Err(format!("java.nio.file.FileAlreadyExistsException: {}", file));
            }
            if !o.is_empty() && !has("CREATE") && !has("CREATE_NEW") && !exists {
                return Err(format!("java.nio.file.NoSuchFileException: {}", file));
            }
            crate::intern::note_effect();
            let done = if has("APPEND") { h.append_file(&file, payload.as_bytes()) } else { h.write_file(&file, payload.as_bytes()) };
            // (Files.write does not make the directory)
            done.map_err(|e| match no_such_file(&e) {
                Some(f) => format!("java.nio.file.NoSuchFileException: {}", f),
                None => e,
            })
        };
        Ok(match run() {
            Ok(()) => exec_result(0, "Finish writing to the file with success!", ""),
            Err(e) => exec_result(1, "", &format!("Serialize error writing to the file: {}", e)),
        })
    }));
    v.push(("IOUtils", "Deserialize", 0, false, |ev, a| {
        let opts = match &a[1] {
            Value::Record(r) if matches!(r.get(str_id("format")), Some(Value::Str(s)) if &*str_of(*s) == "TXT") => r,
            _ => return fail("Deserialize: only [format |-> \"TXT\", charset |-> ...] is supported.".into()),
        };
        let file = match (&a[0], opts.get(str_id("charset"))) {
            (Value::Str(f), Some(Value::Str(_))) => str_of(*f),
            _ => return Ok(exec_result(1, "", "Deserialize error invalid parameters: file and charset must be strings")),
        };
        let h = ev.host.borrow().clone();
        if !h.exists(&file) {
            return Ok(exec_result(1, "", &format!("Deserialize error reading from the file: java.nio.file.NoSuchFileException: {}", file)));
        }
        Ok(match h.read_file(&file) {
            Ok(b) => exec_result(0, &String::from_utf8_lossy(&b), ""),
            Err(e) => exec_result(1, "", &format!("Deserialize error reading from the file: {}", e)),
        })
    }));
    v.push(("IOUtils", "IOExec", 0, false, |ev, a| run_process(ev, "IOExec", &cmd_strings(&a[0], "IOExec")?, None)));
    v.push(("IOUtils", "IOEnvExec", 0, false, |ev, a| {
        let env = env_record(&a[0], "IOEnvExec")?;
        run_process(ev, "IOEnvExec", &cmd_strings(&a[1], "IOEnvExec")?, Some(&env))
    }));
    v.push(("IOUtils", "IOExecTemplate", 0, false, |ev, a| {
        let (cmd, params) = (cmd_strings(&a[0], "IOExecTemplate")?, cmd_strings(&a[1], "IOExecTemplate")?);
        let mut c = vec![];
        for x in &cmd {
            c.push(java_format_in("public static tlc2.value.impl.Value tlc2.overrides.IOUtils.ioExecTemplate(tlc2.value.impl.Value,tlc2.value.impl.Value) throws java.io.IOException,java.lang.InterruptedException", x, &params)?);
        }
        run_process(ev, "IOExecTemplate", &c, None)
    }));
    v.push(("IOUtils", "IOEnvExecTemplate", 0, false, |ev, a| {
        let env = env_record(&a[0], "IOEnvExecTemplate")?;
        let (cmd, params) = (cmd_strings(&a[1], "IOEnvExecTemplate")?, cmd_strings(&a[2], "IOEnvExecTemplate")?);
        let mut c = vec![];
        for x in &cmd {
            c.push(java_format_in("public static tlc2.value.impl.Value tlc2.overrides.IOUtils.ioEnvExecTemplate(tlc2.value.impl.Value,tlc2.value.impl.Value,tlc2.value.impl.Value) throws java.io.IOException,java.lang.InterruptedException", x, &params)?);
        }
        run_process(ev, "IOEnvExecTemplate", &c, Some(&env))
    }));
    // The operators below are TLA+ definitions in TLC (no Java override), computed natively where
    // their inputs are ones `or_definition` describes.
    //
    // IsCausalOrder(log, clock(_)): for the clocks vj of an earlier entry and vi of a later one, filled
    // with 0 to the union D of their domains, happenedBefore(vj, vi) \/ concurrent(vj, vi), which is
    // \E d \in D : vj[d] < vi[d] (if no vj[d] < vi[d], happenedBefore fails, and concurrent needs one).
    // The clock of an entry is asked for once, when the definition first asks for it: log[i]'s before
    // log[j]'s for the pair (i, j), in the definition's order of pairs.
    v.push(("VectorClocks", "IsCausalOrder", 0b10, true, |ev, a| {
        or_definition(ev, "VectorClocks", "IsCausalOrder", a, |ev, a| {
            let Value::Tuple(log) = ev.unthunk(&a[0])? else { return Ok(None) };
            // (an operator with an effect is left to the definition, which applies it more often)
            if log.len() > 1 && !crate::compile::op_same_again(&a[1]) {
                return Ok(None);
            }
            let mut clocks: Vec<Option<Clock>> = vec![None; log.len()];
            for i in 1..log.len() {
                for j in 0..i {
                    for k in [i, j] {
                        if clocks[k].is_none() {
                            // (clock(log[k]) is a call in the definition, one deeper than its body;
                            // `apply_op` does not count one)
                            let d = ev.call_depth.get();
                            ev.call_depth.set(d + 1);
                            let c = ev.apply_op(&a[1], std::slice::from_ref(&log[k]));
                            ev.call_depth.set(d);
                            match vector_clock(&c?) {
                                Some(c) => clocks[k] = Some(c),
                                None => return Ok(None),
                            }
                        }
                    }
                    let ((ki, vi), (kj, vj)) = (clocks[i].as_ref().unwrap(), clocks[j].as_ref().unwrap());
                    // (nodes of two kinds in D: the definition's error)
                    if *ki != 0 && *kj != 0 && ki != kj {
                        return Ok(None);
                    }
                    // merge the two sorted clocks; a node missing from one is 0 there
                    let (mut p, mut q, mut less) = (0, 0, false);
                    while !less && (p < vi.len() || q < vj.len()) {
                        let (x, y) = if q == vj.len() || p < vi.len() && vi[p].0 < vj[q].0 {
                            p += 1;
                            (vi[p - 1].1, 0)
                        } else if p == vi.len() || vj[q].0 < vi[p].0 {
                            q += 1;
                            (0, vj[q - 1].1)
                        } else {
                            p += 1;
                            q += 1;
                            (vi[p - 1].1, vj[q - 1].1)
                        };
                        less = y < x;
                    }
                    if !less {
                        return Ok(Some(Value::Bool(false)));
                    }
                }
            }
            Ok(Some(Value::Bool(true)))
        })
    }));
    // x ^^ y == IF x >= y THEN Xor(x, y, 0, x) ELSE Xor(y, x, 0, y), and Xor is the native override.
    v.push(("Bitwise", "^^", 0, true, |ev, a| {
        or_definition(ev, "Bitwise", "^^", a, |ev, a| match (ev.unthunk(&a[0])?, ev.unthunk(&a[1])?) {
            (Value::Int(x), Value::Int(y)) => Ok(Some(Value::Int(x ^ y))),
            _ => Ok(None),
        })
    }));
    // SubSeqs(s) == { SubSeq(s, i+1, j) : i, j \in 0..Len(s) }
    v.push(("SequencesExt", "SubSeqs", 0, true, |ev, a| {
        or_definition(ev, "SequencesExt", "SubSeqs", a, |ev, a| {
            let s = ev.unthunk(&a[0])?;
            if let Value::Tuple(t) = &s {
                if !simple_kind(t, &mut 0) {
                    return Ok(None);
                }
            }
            let Some(s) = Seqish::of(&s) else { return Ok(None) };
            // (TLC varies i fastest: the strings are made in its order)
            let n = s.len();
            let mut out = Vec::with_capacity((n + 1) * (n + 1));
            for j in 0..=n {
                for i in 0..=n {
                    out.push(s.sub(i, j));
                }
            }
            Ok(Some(set_as_made(out)))
        })
    }));
    // IndexFirstSubSeq(s, t): the position in t of the first occurrence of s (the CHOOSE picks the
    // shortest prefix of t that has s in it). Without one the CHOOSE fails, in the definition. (Of
    // strings, the definition makes every substring of the prefixes it tries, which have their
    // place in TLC's order of strings: it is left to the definition.)
    v.push(("SequencesExt", "IndexFirstSubSeq", 0, true, |ev, a| {
        or_definition(ev, "SequencesExt", "IndexFirstSubSeq", a, |ev, a| {
            let (t, s) = (ev.unthunk(&a[1])?, ev.unthunk(&a[0])?);
            let found = match (&s, &t) {
                (Value::Tuple(x), Value::Tuple(y)) => {
                    let mut kind = 0;
                    if !simple_kind(x, &mut kind) || !simple_kind(y, &mut kind) {
                        return Ok(None);
                    }
                    // (of one kind, integers or strings, which compare without failing)
                    let eq = |p: &Value, q: &Value| matches!(val_eq(p, q), Ok(true));
                    (x.len() <= y.len()).then(|| (0..=y.len() - x.len()).find(|&st| x.iter().zip(&y[st..]).all(|(p, q)| eq(p, q)))).flatten()
                }
                _ => return Ok(None),
            };
            Ok(found.map(|st| Value::Int(st as i64 + 1)))
        })
    }));
    // ReplaceSubSeqAt(i, r, s, t) ==
    //   LET prefix == SubSeq(t, 1, i - 1)  suffix == SubSeq(t, i + Len(s), Len(t))  IN prefix \o r \o suffix
    // in the definition's order: t and i, the prefix, r, prefix \o r, s, the suffix, the whole (a
    // string made is new to TLC's order of strings, `intern`, when it is made).
    v.push(("SequencesExt", "ReplaceSubSeqAt", 0, true, |ev, a| {
        or_definition(ev, "SequencesExt", "ReplaceSubSeqAt", a, |ev, a| {
            let in_int = |x: i64| (-2147483648..=2147483647).contains(&x);
            let t = ev.unthunk(&a[3])?;
            let Some(ts) = Seqish::of(&t) else { return Ok(None) };
            let Value::Int(i) = ev.unthunk(&a[0])? else { return Ok(None) };
            let lt = ts.len() as i64;
            // (a bound outside the sequence, or out of TLC's integers, is the definition's error)
            let end = i - 1;
            if !in_int(end) || end >= 1 && end > lt {
                return Ok(None);
            }
            let prefix = ts.sub(0, end.max(0) as usize);
            let pr = match (&prefix, &ev.unthunk(&a[1])?) {
                (Value::Tuple(p), Value::Tuple(r)) => tuple_of(p.iter().chain(r.iter()).cloned().collect()),
                (Value::Str(p), Value::Str(r)) => mk_str(&format!("{}{}", str_of(*p), str_of(*r))),
                _ => return Ok(None),
            };
            let s = ev.unthunk(&a[2])?;
            let ls = match &s {
                Value::Tuple(x) => x.len(),
                Value::Str(x) => match bmp_chars(*x) {
                    Some(c) => c.len(),
                    None => return Ok(None),
                },
                _ => return Ok(None),
            };
            let from = i + ls as i64;
            if !in_int(from) || from <= lt && from < 1 {
                return Ok(None);
            }
            let suffix = if from > lt { ts.sub(0, 0) } else { ts.sub(from as usize - 1, lt as usize) };
            Ok(Some(match (pr, suffix) {
                (Value::Tuple(p), Value::Tuple(q)) => tuple_of(p.iter().chain(q.iter()).cloned().collect()),
                (Value::Str(p), Value::Str(q)) => mk_str(&format!("{}{}", str_of(p), str_of(q))),
                _ => return Ok(None),
            }))
        })
    }));
    let _ = Ordering::Equal;
    v
}
