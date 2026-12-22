//! TypeScript / TSX と Swift の構文木を共通の定義・呼び出しに変換する。
//! 型検査なしに受け手やオーバーロードを決められない呼び出しは候補に残す。

use super::*;
use tree_sitter::Node;

fn text<'s>(node: Node<'_>, src: &'s str) -> &'s str {
    &src[node.byte_range()]
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn field<'a>(node: Node<'a>, name: &str) -> Option<Node<'a>> {
    node.child_by_field_name(name)
}

const DEFAULT_EXPORT: &str = "default";
const STAR_EXPORT: &str = "*";

/// 宣言に付いた `export` 以外の公開。`export { a as b } from './m'` は exported=b / local=a / module=./m。
/// module が空なら同じ file の定義。
pub(crate) struct Export {
    pub(crate) exported: String,
    pub(crate) local: String,
    pub(crate) module: String,
}

fn ts_exports(root: Node<'_>, src: &str, imports: &HashMap<String, (String, String)>) -> Vec<Export> {
    let mut out = Vec::new();
    let mut push = |exported: &str, local: &str, module: &str| {
        // import した物をそのまま公開する形は、import 元からの re-export と同じ。
        let (local, module) = match imports.get(local).filter(|_| module.is_empty()) {
            Some((original, from)) => (original.as_str(), from.as_str()),
            None => (local, module),
        };
        out.push(Export { exported: exported.into(), local: local.into(), module: module.into() });
    };
    for stmt in children(root).into_iter().filter(|n| n.kind() == "export_statement") {
        let module = field(stmt, "source").map_or("", |s| text(s, src).trim_matches(['"', '\'']));
        let parts = children(stmt);
        if let Some(clause) = parts.iter().find(|n| n.kind() == "export_clause") {
            for spec in children(*clause) {
                if let Some(name) = field(spec, "name") {
                    push(text(field(spec, "alias").unwrap_or(name), src), text(name, src), module);
                }
            }
        } else if !module.is_empty() {
            if !parts.iter().any(|n| n.kind() == "namespace_export") {
                push(STAR_EXPORT, STAR_EXPORT, module);
            }
        } else if (0..stmt.child_count()).any(|i| stmt.child(i as u32).is_some_and(|n| n.kind() == "default")) {
            let target = match field(stmt, "declaration") {
                Some(decl) => field(decl, "name"),
                None => field(stmt, "value").and_then(|v| default_value(v, src)),
            };
            if let Some(name) = target {
                push(DEFAULT_EXPORT, text(name, src), "");
            }
        }
    }
    out
}

/// `export default Foo` / `export default memo(Foo)` の Foo。
fn default_value<'a>(value: Node<'a>, src: &str) -> Option<Node<'a>> {
    let value = unwrapped(value)?;
    if value.kind() == "call_expression" {
        let wrapper = text(field(value, "function")?, src);
        if !matches!(wrapper.trim_start_matches("React."), "memo" | "forwardRef") {
            return None;
        }
        return default_value(field(value, "arguments")?.named_child(0)?, src);
    }
    (value.kind() == "identifier").then_some(value)
}

/// 分割代入を含む束縛パターンが導入する名前。`{ a, b: c, d = 1, ...r }` は a c d r。
fn pattern_names<'s>(node: Node<'_>, src: &'s str, out: &mut Vec<&'s str>) {
    match node.kind() {
        "identifier" | "simple_identifier" | "shorthand_property_identifier_pattern" => out.push(text(node, src).trim_matches('`')),
        "pair_pattern" => out.extend(field(node, "value").into_iter().flat_map(|n| names_of(n, src))),
        "object_assignment_pattern" | "assignment_pattern" => out.extend(field(node, "left").into_iter().flat_map(|n| names_of(n, src))),
        "object_pattern" | "array_pattern" | "rest_pattern" | "pattern" => {
            for child in children(node) {
                pattern_names(child, src, out);
            }
        }
        _ => {}
    }
}

fn names_of<'s>(node: Node<'_>, src: &'s str) -> Vec<&'s str> {
    let mut out = Vec::new();
    pattern_names(node, src, &mut out);
    out
}

type Span = std::ops::Range<usize>;

/// 宣言や引数の名前が見える範囲。関数の「型」の引数名 (`cb: (save: X) => void`) は何も束縛しない。
fn block_span(node: Node<'_>) -> Option<Span> {
    let mut block = node;
    loop {
        match block.kind() {
            "statement_block" | "statements" | "arrow_function" | "function_expression" | "function_declaration"
            | "generator_function" | "generator_function_declaration" | "method_definition" | "init_declaration"
            | "lambda_literal" => return Some(block.byte_range()),
            "function_type" | "constructor_type" | "call_signature" | "construct_signature" | "method_signature"
            | "abstract_method_signature" | "function_signature" => return None,
            _ => {}
        }
        match block.parent() {
            Some(p) => block = p,
            None => return Some(block.byte_range()),
        }
    }
}

/// Swift の `if let x` / `guard let x` / `for x in` / `case .some(let x)` の x が見える範囲。
/// `if let save = save()` の右辺は外側の save なので、範囲は本文から始める。
fn swift_binding_span(ident: Node<'_>) -> Option<Span> {
    let mut owner = ident.parent()?;
    loop {
        match owner.kind() {
            "guard_statement" => {
                let block = owner.parent()?;
                return Some(owner.end_byte()..block.end_byte());
            }
            "if_statement" | "while_statement" | "for_statement" | "switch_entry" | "catch_block" => {
                // 本体が空だと statements が無い。else 側の物と取り違えない。
                let mut parts = children(owner).into_iter().take_while(|n| n.kind() != "else");
                let body = parts.find(|n| n.kind() == "statements" && n.start_byte() >= ident.end_byte())?;
                return Some(body.byte_range());
            }
            "property_declaration" | "statements" | "function_body" => return None, // let は宣言側で扱う
            _ => owner = owner.parent()?,
        }
    }
}

/// node が関数の中に導入する名前と、それぞれが見える範囲。
fn bindings<'s>(node: Node<'_>, src: &'s str, lang: u32) -> Vec<(&'s str, Span)> {
    if lang == LANG_SWIFT && matches!(node.kind(), "if_statement" | "guard_statement" | "while_statement" | "pattern") {
        let mut cursor = node.walk();
        return node
            .children_by_field_name("bound_identifier", &mut cursor)
            .filter_map(|n| Some((text(n, src).trim_matches('`'), swift_binding_span(n)?)))
            .collect();
    }
    let (pattern, span) = match node.kind() {
        "required_parameter" | "optional_parameter" => (field(node, "pattern"), block_span(node)),
        "parameter" | "variable_declarator" | "lambda_parameter" => (field(node, "name"), block_span(node)),
        "property_declaration" => {
            let from = if lang == LANG_SWIFT { node.end_byte() } else { 0 };
            (field(node, "name"), block_span(node).map(|r| r.start.max(from)..r.end))
        }
        "arrow_function" => (field(node, "parameter"), Some(node.byte_range())),
        "for_in_statement" if field(node, "kind").is_some() => (field(node, "left"), field(node, "body").map(|n| n.byte_range())),
        "catch_clause" => (field(node, "parameter"), Some(node.byte_range())),
        _ => return Vec::new(),
    };
    let (Some(pattern), Some(span)) = (pattern, span) else { return Vec::new() };
    names_of(pattern, src).into_iter().map(|n| (n, span.clone())).collect()
}

fn ts_imports(root: Node<'_>, src: &str) -> HashMap<String, (String, String)> {
    let mut imports = HashMap::new();
    for stmt in children(root).into_iter().filter(|n| n.kind() == "import_statement") {
        let Some(source) = field(stmt, "source") else { continue };
        let module = text(source, src).trim_matches(['"', '\'']);
        let mut stack = children(stmt);
        while let Some(n) = stack.pop() {
            match n.kind() {
                "import_specifier" => {
                    if let Some(name) = field(n, "name") {
                        let local = field(n, "alias").unwrap_or(name);
                        imports.insert(text(local, src).into(), (text(name, src).into(), module.into()));
                    }
                }
                "import_clause" | "named_imports" => stack.extend(children(n)),
                // default import の手元の名前は自由に付けられる。実体は相手の export から引く。
                "identifier" => {
                    imports.insert(text(n, src).into(), (DEFAULT_EXPORT.into(), module.into()));
                }
                _ => {}
            }
        }
    }
    imports
}

// 式として値を渡す位置だけを拾う。引数ラベル、宣言名、型、通常の文字列や
// コメントは除外する。呼び出しそのものは親の call_expression で一度だけ扱う。
fn value_position(node: Node<'_>, src: &str) -> bool {
    let Some(p) = node.parent() else { return false };
    match p.kind() {
        "arguments" | "array" | "array_literal" | "return_statement" | "jsx_expression" => true,
        "selector_expression" | "nil_coalescing_expression" => true,
        "tuple_expression" => node.next_sibling().is_none_or(|n| n.kind() != ":"),
        "dictionary_literal" => node.prev_sibling().is_some_and(|n| n.kind() == ":"),
        "binary_expression" => field(p, "operator").is_some_and(|op| matches!(text(op, src), "&&" | "||" | "??")),
        "object" => node.kind() == "shorthand_property_identifier",
        "value_argument"
        | "pair"
        | "variable_declarator"
        | "property_declaration"
        | "public_field_definition"
        | "required_parameter"
        | "optional_parameter" => field(p, "value") == Some(node),
        "control_transfer_statement" | "assignment" => field(p, "result") == Some(node),
        "assignment_expression" => field(p, "right") == Some(node),
        "arrow_function" => field(p, "body") == Some(node),
        "ternary_expression" => field(p, "condition") != Some(node) && p.named_child(0) != Some(node),
        "statements" => p.named_child_count() == 1, // Swift の暗黙 return
        "member_expression" => {
            field(p, "object") == Some(node)
                && field(p, "property").is_some_and(|n| matches!(text(n, src), "bind" | "call" | "apply"))
        }
        _ => false,
    }
}

// 括弧、型注釈、non-null assertion を剥がして識別子に戻す。
fn unwrapped(mut n: Node<'_>) -> Option<Node<'_>> {
    while matches!(
        n.kind(),
        "parenthesized_expression"
            | "non_null_expression"
            | "as_expression"
            | "satisfies_expression"
            | "instantiation_expression"
    ) {
        n = n.named_child(0)?;
    }
    Some(n)
}

fn call(node: Node<'_>, src: &str, lang: u32) -> Option<RawCall> {
    let mut as_value = false;
    let callee = match node.kind() {
        "call_expression" if lang == LANG_SWIFT => {
            // Swift の refresh(_:) は引数を渡しておらず、関数を指している。
            as_value = node
                .named_child(1)
                .and_then(|n| n.named_child(0))
                .and_then(|n| n.named_child(0))
                .is_some_and(|arg| field(arg, "reference_specifier").is_some());
            node.named_child(0)?
        }
        "call_expression" => field(node, "function")?,
        "new_expression" => field(node, "constructor")?,
        "jsx_opening_element" | "jsx_self_closing_element" => {
            let name = field(node, "name")?;
            if !text(name, src).starts_with(char::is_uppercase) {
                return None;
            }
            name
        }
        "identifier"
        | "simple_identifier"
        | "shorthand_property_identifier"
        | "navigation_expression"
        | "member_expression"
        | "subscript_expression"
        | "parenthesized_expression"
        | "non_null_expression"
        | "as_expression"
        | "satisfies_expression"
        | "instantiation_expression"
            if value_position(node, src) =>
        {
            as_value = true;
            node
        }
        _ => return None,
    };
    let callee = unwrapped(callee)?;
    let (name, receiver) = match callee.kind() {
        "simple_identifier" | "identifier" | "shorthand_property_identifier" => (callee, None),
        "navigation_expression" => (field(field(callee, "suffix")?, "suffix")?, field(callee, "target")),
        "member_expression" => (field(callee, "property")?, field(callee, "object")),
        "subscript_expression" => {
            // obj["save"]() は受け手不明の候補。obj[key]() の変数名は使わない。
            let index = field(callee, "index")?;
            if index.kind() != "string" || index.named_child_count() != 1 {
                return None;
            }
            (index.named_child(0)?, field(callee, "object"))
        }
        _ => return None,
    };
    let ident = text(name, src).trim_matches('`');
    if name.is_missing() || ident.is_empty() {
        return None;
    }
    Some(RawCall {
        name: ident.into(),
        line: name.start_position().row as u32 + 1,
        col: name.start_byte() as u32, // TS / Swift ではローカル束縛の範囲との照合用
        is_method: receiver.is_some(),
        self_recv: receiver.is_some_and(|r| matches!(text(r, src), "this" | "self" | "Self")),
        as_value,
        ..Default::default()
    })
}

// コンテナと呼び出し元を分ける。SwiftUI の body やアロー関数も呼び出し元を持つ。
#[derive(Clone, Copy, Default)]
struct Scope {
    container: Option<usize>,
    owner: Option<usize>,
}

/// `it` / `test.only` / `it.each([…])` / `it.each`…`` の根元の `it` / `test`。
/// `test.describe` (Playwright のまとまり) や `regex.test` はテストではない。
fn test_runner<'s>(callee: Node<'_>, src: &'s str) -> Option<&'s str> {
    match callee.kind() {
        "identifier" => Some(text(callee, src)).filter(|n| matches!(*n, "it" | "test")),
        "call_expression" => test_runner(field(callee, "function")?, src),
        "member_expression" => {
            let modifier = text(field(callee, "property")?, src);
            matches!(
                modifier,
                "only" | "skip" | "each" | "for" | "concurrent" | "sequential" | "failing" | "fails" | "fixme" | "slow" | "skipIf" | "runIf"
            )
            .then(|| test_runner(field(callee, "object")?, src))?
        }
        _ => None,
    }
}

// test("description", () => …) / it.each(rows)(`description`, options, function () { … })。
// 題名が式なら式の綴りをそのまま名前にする。本体の関数が無い呼び出しはテストにしない。
fn ts_test(node: Node<'_>, src: &str) -> Option<RawSym> {
    let runner = test_runner(field(node, "function")?, src)?;
    let args = children(field(node, "arguments")?);
    let title = args.first()?;
    if !args[1..].iter().any(|f| matches!(f.kind(), "arrow_function" | "function_expression")) {
        return None;
    }
    let title = text(*title, src).trim_matches(['"', '\'', '`']).split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return None;
    }
    let title = trim_src(&title);
    Some(RawSym {
        name: format!("{runner}({title})"),
        kind: K_FN,
        is_test: true,
        line: node.start_position().row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
        ..Default::default()
    })
}

/// 囲みの class が `XCTestCase` (か `…TestCase` という自前の基底) を継承しているか。
fn inherits_test_case(node: Node<'_>, src: &str) -> bool {
    let mut cur = node.parent();
    while let Some(n) = cur {
        if n.kind() == "class_declaration" {
            return children(n).into_iter().any(|c| c.kind() == "inheritance_specifier" && text(c, src).ends_with("TestCase"));
        }
        cur = n.parent();
    }
    false
}

/// 囲む定義の無いコールバック (`describe(…, () => { … })`) の中なら、その行。中の定義は外から見えない。
fn callback_line(node: Node<'_>) -> Option<usize> {
    let mut cur = node.parent()?;
    while !matches!(cur.kind(), "arrow_function" | "function_expression") {
        cur = cur.parent()?;
    }
    Some(cur.start_position().row + 1)
}

fn declaration(node: Node<'_>, src: &str, lang: u32, scope: Scope, syms: &[RawSym]) -> Option<RawSym> {
    let method = if scope.container.is_some() { K_METHOD } else { K_FN };
    let mut body = field(node, "body");
    let mut name = field(node, "name");
    let mut span = node;
    let kind = match node.kind() {
        "class_declaration" if lang == LANG_SWIFT => match field(node, "declaration_kind")?.kind() {
            "struct" => K_STRUCT,
            "enum" => K_ENUM,
            "actor" => K_ACTOR,
            "extension" => K_EXTENSION,
            _ => K_CLASS,
        },
        "class_declaration" | "abstract_class_declaration" => K_CLASS,
        "protocol_declaration" => K_PROTOCOL,
        "interface_declaration" => K_INTERFACE,
        "type_alias_declaration" | "typealias_declaration" => K_TYPE,
        "enum_declaration" => K_ENUM,
        "function_declaration"
        | "function_signature"
        | "generator_function_declaration"
        | "protocol_function_declaration"
        | "method_definition"
        | "method_signature"
        | "abstract_method_signature" => method,
        "init_declaration" => K_METHOD,
        "variable_declarator" | "public_field_definition" | "property_declaration" => {
            // ローカル変数は定義として出さず、初期化式の呼び出しは外側の関数に付ける。
            if scope.owner.is_some() {
                return None;
            }
            if node.kind() == "variable_declarator" {
                span = node.parent()?;
            }
            let value = field(node, "value");
            if let Some(f) = value.filter(|v| matches!(v.kind(), "arrow_function" | "function_expression")) {
                body = field(f, "body");
                method
            } else {
                body = field(node, "computed_value").or(value);
                if scope.container.is_some() { K_PROPERTY } else { K_CONST }
            }
        }
        _ => return None,
    };
    if let Some(export) = span.parent().filter(|n| n.kind() == "export_statement") {
        span = export;
    }
    if let Some(pattern) = name.filter(|n| n.kind() == "pattern") {
        name = field(pattern, "bound_identifier");
    }
    let ident = if node.kind() == "init_declaration" {
        "init"
    } else {
        let name = name?;
        if name.is_missing() || matches!(name.kind(), "array_pattern" | "object_pattern" | "computed_property_name") {
            return None;
        }
        text(name, src).trim_matches(['`', '"', '\''])
    };
    if ident.is_empty() {
        return None;
    }
    let end = body.map_or(span.end_byte(), |b| b.start_byte());
    let header = src[span.start_byte()..end].trim_end_matches([' ', '\t', '\n', '\r', '=', ';']);
    let words: Vec<_> = header.split_whitespace().collect();
    let sig = trim_src(&words.join(" "));
    let container = scope.container.map(|i| syms[i].name.clone()).unwrap_or_default();
    let vis = if words.contains(&"private") || words.contains(&"fileprivate") || ident.starts_with('#') {
        V_PRIV
    } else if words.contains(&"public")
        || words.contains(&"open")
        || words.first() == Some(&"export")
        || (lang == LANG_TS && !container.is_empty())
    {
        V_PUB
    } else if lang == LANG_SWIFT {
        V_CRATE
    } else {
        V_PRIV
    };
    let is_test = lang == LANG_SWIFT
        && (header.contains("@Test")
            || (kind == K_METHOD
                && ident.starts_with("test")
                && (container.ends_with("Tests") || inherits_test_case(node, src))));
    let doc = span
        .prev_named_sibling()
        .filter(|n| n.end_position().row + 1 == span.start_position().row)
        .map(|n| text(n, src))
        .filter(|s| s.starts_with("///") || s.starts_with("/**"))
        .and_then(|s| s.lines().map(|l| l.trim_matches(['/', '*', ' ', '\t'])).find(|l| !l.is_empty()))
        .map(trim_src)
        .unwrap_or_default();
    // 関数の中の定義とオブジェクトの method は、外から裸の名前では呼べない。所有者の名前を持たせて区別する。
    let in_object = node.parent().is_some_and(|p| p.kind() == "object");
    let module = match scope.owner {
        Some(i) => syms[i].name.clone(),
        None if in_object => "object".into(),
        None if container.is_empty() => callback_line(node).map(|l| format!("callback:{l}")).unwrap_or_default(),
        None => String::new(),
    };
    Some(RawSym {
        name: ident.into(),
        module,
        kind,
        vis,
        container,
        sig,
        doc,
        is_test,
        is_async: words.contains(&"async"),
        line: span.start_position().row as u32 + 1,
        end_line: span.end_position().row as u32 + 1,
        ..Default::default()
    })
}

pub(super) fn extract(path: &Path, src: &str, lang: u32) -> Option<FileFacts> {
    let grammar = match lang {
        LANG_SWIFT => tree_sitter_swift::LANGUAGE,
        LANG_TS if path.extension().is_some_and(|ext| ext == "tsx") => tree_sitter_typescript::LANGUAGE_TSX,
        LANG_TS => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        _ => return None,
    };
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&grammar.into()).expect("tree-sitter grammar version");
    let tree = parser.parse(src, None)?;
    let root = tree.root_node();
    let imports = if lang == LANG_TS { ts_imports(root, src) } else { HashMap::new() };
    let mut out = FileFacts { hash: hash_u32(src), loc: src.lines().count() as u32, ..Default::default() };
    // 名前 → (見える範囲, 関数の中の定義ならその所有者)。所有者なし = 引数 / 局所変数。
    let mut locals = HashMap::<&str, Vec<(Span, Option<String>)>>::new();
    let mut stack = vec![(root, Scope::default())];
    while let Some((node, mut scope)) = stack.pop() {
        let outer = scope;
        let test = lang == LANG_TS && node.kind() == "call_expression" && scope.owner.is_none();
        let test_sym = test.then(|| ts_test(node, src)).flatten();
        let is_runner = test_sym.is_some();
        let sym = test_sym.or_else(|| declaration(node, src, lang, scope, &out.syms));
        // 別名 import の展開前に、同じ綴りの引数と局所変数をスコープ内だけ除く。`describe(…, () => …)` や
        // `forEach(x => …)` の中は囲む定義が無くても局所。そこで定義として拾った物は隠さない。
        let local = outer.owner.is_some()
            || sym.is_none()
                && (matches!(node.kind(), "for_in_statement" | "catch_clause") || block_span(node).is_some_and(|r| r != root.byte_range()));
        if local {
            for (name, span) in bindings(node, src, lang) {
                locals.entry(name).or_default().push((span, None));
            }
        }
        if let Some(sym) = sym {
            let i = out.syms.len();
            if !sym.module.is_empty()
                && node.kind() != "method_definition"
                && let (Some(name), Some(span)) = (field(node, "name"), node.parent().and_then(block_span))
            {
                locals.entry(text(name, src).trim_matches('`')).or_default().push((span, Some(sym.module.clone())));
            }
            if matches!(sym.kind, K_CLASS | K_ACTOR | K_ENUM | K_STRUCT | K_EXTENSION | K_INTERFACE | K_PROTOCOL) {
                scope = Scope { container: Some(i), owner: None };
            } else {
                scope.owner = Some(i);
            }
            out.syms.push(sym);
        }
        if !is_runner && let Some(rc) = call(node, src, lang) {
            if let Some(i) = scope.owner {
                out.syms[i].calls.push(rc);
            } else {
                out.item_calls.push(rc);
            }
        }
        stack.extend(children(node).into_iter().rev().map(|child| (child, scope)));
    }
    for calls in out.syms.iter_mut().map(|s| &mut s.calls).chain([&mut out.item_calls]) {
        calls.retain_mut(|c| {
            if c.is_method {
                return true;
            }
            // 重なったら一番内側の束縛が勝つ。
            let inner = locals.get(c.name.as_str()).and_then(|v| {
                v.iter().filter(|(r, _)| r.contains(&(c.col as usize))).min_by_key(|(r, _)| r.len())
            });
            match inner {
                Some((_, None)) => return false,
                Some((_, Some(owner))) => c.qualifier = Some(owner.clone()),
                None => {
                    if let Some((original, module)) = imports.get(&c.name) {
                        c.qual_root.clone_from(module);
                        if original == DEFAULT_EXPORT {
                            c.qualifier = Some(original.clone()); // 呼び名は手元の名前のまま残す
                        } else {
                            c.name.clone_from(original);
                        }
                    }
                }
            }
            true
        });
    }
    if lang == LANG_TS {
        out.exports = ts_exports(root, src, &imports);
    }
    Some(out)
}

/// `tsconfig.json` / `tsconfig.app.json` / `tsconfig.base.json` …。増分 update も同じ判定で再解決を起こす。
pub(crate) fn is_ts_config(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("tsconfig") && n.ends_with(".json"))
}

/// tsconfig は JSON ではなくコメントと末尾カンマを許す形式 (`tsc --init` や Vite の雛形がそう出す)。
fn strip_jsonc(src: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(src.len());
    let mut it = src.trim_start_matches('\u{feff}').chars().peekable();
    let mut in_str = false;
    while let Some(c) = it.next() {
        if in_str {
            out.push(c);
            match c {
                '\\' => out.extend(it.next()),
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match (c, it.peek()) {
            ('/', Some('/')) => while it.next_if(|&n| n != '\n').is_some() {},
            ('/', Some('*')) => {
                it.next();
                let mut prev = ' ';
                for n in it.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            ('}' | ']', _) => {
                let last = out.iter().rposition(|p| !p.is_whitespace());
                if let Some(i) = last.filter(|&i| out[i] == ',') {
                    out.remove(i);
                }
                out.push(c);
            }
            _ => {
                in_str = c == '"';
                out.push(c);
            }
        }
    }
    out.into_iter().collect()
}

/// `.` / `..` を畳む (file system は見ない)。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            _ => out.push(part),
        }
    }
    out
}

// 最寄りの tsconfig.json の単一転送先だけ。設定を実行したりリポジトリ外のファイルを読んだりしない。
#[derive(Default)]
struct Aliases {
    base: Option<PathBuf>,
    paths: Option<HashMap<String, Vec<PathBuf>>>, // 転送先は絶対パス
}

impl Aliases {
    /// `extends` をたどり、自分に paths が無ければ `references` の先 (Vite の tsconfig.app.json) からも集める。
    /// `configs` = 索引済みの tsconfig だけを読む。
    fn load(path: &Path, configs: &HashSet<PathBuf>, seen: &mut HashSet<PathBuf>) -> Self {
        let mut out = Self::default();
        if !configs.contains(path) || !seen.insert(path.to_owned()) {
            return out;
        }
        let Some(config) = read_text_file(path).and_then(|s| serde_json::from_str::<serde_json::Value>(&strip_jsonc(&s)).ok()) else {
            return out;
        };
        let dir = path.parent().unwrap_or(Path::new(""));
        let target = |s: &str| {
            let p = normalize(&dir.join(s));
            if s.ends_with(".json") { p } else { PathBuf::from(format!("{}.json", p.display())) }
        };
        let parents = match config.get("extends") {
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).collect(),
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            _ => Vec::new(),
        };
        for parent in parents.into_iter().filter(|p| p.starts_with('.')) {
            let p = Self::load(&target(parent), configs, seen);
            out.base = p.base.or(out.base);
            out.paths = p.paths.or(out.paths);
        }
        let option = |k: &str| config.get("compilerOptions").and_then(|o| o.get(k));
        if let Some(base) = option("baseUrl").and_then(|v| v.as_str()) {
            out.base = Some(normalize(&dir.join(base)));
        }
        let paths = option("paths").and_then(|v| serde_json::from_value::<HashMap<String, Vec<String>>>(v.clone()).ok());
        if let Some(paths) = paths {
            let base = out.base.as_deref().unwrap_or(dir);
            let resolved = paths.into_iter().map(|(k, v)| (k, v.iter().map(|t| base.join(t)).collect()));
            out.paths = Some(resolved.collect());
        }
        if out.paths.is_none() {
            let refs = config.get("references").and_then(|r| r.as_array()).into_iter().flatten();
            let mut merged = HashMap::<String, Vec<PathBuf>>::new();
            for r in refs.filter_map(|r| r.get("path")?.as_str()).filter(|r| r.ends_with(".json")) {
                for (pattern, targets) in Self::load(&target(r), configs, seen).paths.unwrap_or_default() {
                    let known = merged.entry(pattern).or_default();
                    // 参照先どうしで転送先が違えば複数になり、expand が確定を避ける。
                    known.extend(targets.into_iter().filter(|t| !known.contains(t)).collect::<Vec<_>>());
                }
            }
            out.paths = Some(merged).filter(|m| !m.is_empty());
        }
        out
    }

    fn expand(&self, module: &str) -> Option<PathBuf> {
        let paths = self.paths.as_ref()?;
        if let Some(matches) = paths.get(module) {
            let [target] = matches.as_slice() else { return None };
            return Some(target.clone());
        }
        let (_, suffix, targets) = paths
            .iter()
            .filter_map(|(pattern, targets)| {
                let prefix = pattern.strip_suffix('*')?;
                Some((prefix.len(), module.strip_prefix(prefix)?, targets))
            })
            .max_by_key(|(len, _, _)| *len)?;
        let [target] = targets.as_slice() else { return None };
        Some(PathBuf::from(target.to_str()?.replace('*', suffix)))
    }
}

struct Definition {
    id: EntityId,
    file: EntityId,
    container: String,
    /// 関数の中 / オブジェクトの中の定義ならその所有者。空 = file 直下か class の member。
    nested_in: String,
    exported: bool,
    /// `create(…)` / `memo(…)` で作った値。呼び出し先にはなるが、値として渡されても callback とは限らない。
    is_const: bool,
}

#[derive(Default)]
pub(super) struct Definitions {
    paths: HashMap<EntityId, PathBuf>,
    /// TS の file を、path そのものと拡張子を除いた path の両方から引く。
    ts_files: HashMap<PathBuf, Vec<EntityId>>,
    exports: HashMap<EntityId, Vec<Export>>,
    aliases: HashMap<PathBuf, Aliases>,
    by_name: HashMap<(u32, String), Vec<Definition>>,
    consts: HashSet<EntityId>,
}

/// file ごとの export を表に載せる (増分 update は変わっていない file の分をここから読む)。
pub(crate) fn insert_exports(export_t: &Table, exports: &[(EntityId, Export)]) {
    for (file, e) in exports {
        export_t
            .insert()
            .set("exported", e.exported.as_str())
            .set("local", e.local.as_str())
            .set("module", e.module.as_str())
            .set("file", Value::Ref(*file))
            .commit()
            .unwrap();
    }
}

/// 変更/削除された file の export を消し、公開していた名前を再解決の対象に加える。
pub(crate) fn purge_exports(export_t: &Table, file: EntityId, affected: &mut HashSet<String>) {
    for e in export_t.all().where_ref("file", file).find().unwrap() {
        affected.insert(txt(export_t.entity(e).get("exported")));
        export_t.entity(e).delete().unwrap();
    }
}

/// 定義名の変化が、改名つきの export を通って届く名前まで広げる。返り値 = `export *` を持つか。
pub(crate) fn spread_through_exports(export_t: &Table, names: &mut HashSet<String>) {
    let renames: Vec<(String, String)> = export_t
        .all()
        .find()
        .unwrap()
        .into_iter()
        .map(|e| (txt(export_t.entity(e).get("local")), txt(export_t.entity(e).get("exported"))))
        .filter(|(local, exported)| local != exported)
        .collect();
    let mut grown = true;
    while grown {
        grown = false;
        for (local, exported) in &renames {
            if names.contains(local) && names.insert(exported.clone()) {
                grown = true;
            }
        }
    }
}

impl Definitions {
    pub(super) fn load(files: &Table, syms: &Table, exports: &Table) -> Self {
        let mut out = Self::default();
        for lang in [LANG_TS, LANG_SWIFT] {
            for f in files.where_eq("lang", lang).find().unwrap() {
                let path = PathBuf::from(txt(files.entity(f).get("path")));
                if lang == LANG_TS {
                    out.ts_files.entry(path.with_extension("")).or_default().push(f);
                    out.ts_files.entry(path.clone()).or_default().push(f);
                }
                out.paths.insert(f, path);
            }
            for id in syms.where_eq("lang", lang).find().unwrap() {
                let s = syms.entity(id);
                let kind = num(s.get("kind"));
                let is_const = lang == LANG_TS && kind == K_CONST;
                if !is_const && !matches!(kind, K_FN | K_METHOD | K_CLASS | K_STRUCT | K_ACTOR) {
                    continue;
                }
                if is_const {
                    out.consts.insert(id);
                }
                let d = Definition {
                    id,
                    file: ref_of(s.get("file")),
                    container: txt(s.get("container")),
                    nested_in: txt(s.get("module")),
                    exported: num(s.get("vis")) == V_PUB,
                    is_const,
                };
                out.by_name.entry((lang, txt(s.get("name")))).or_default().push(d);
            }
        }
        if out.ts_files.is_empty() {
            return out;
        }
        for id in exports.all().find().unwrap() {
            let e = exports.entity(id);
            out.exports.entry(ref_of(e.get("file"))).or_default().push(Export {
                exported: txt(e.get("exported")),
                local: txt(e.get("local")),
                module: txt(e.get("module")),
            });
        }
        let texts = files.where_eq("lang", LANG_TEXT).find().unwrap();
        let configs: HashSet<PathBuf> =
            texts.into_iter().map(|f| PathBuf::from(txt(files.entity(f).get("path")))).filter(|p| is_ts_config(p)).collect();
        for p in configs.iter().filter(|p| p.ends_with("tsconfig.json")) {
            if let Some(dir) = p.parent() {
                out.aliases.insert(dir.to_owned(), Aliases::load(p, &configs, &mut HashSet::new()));
            }
        }
        out
    }

    pub(super) fn resolve(&self, cs: &CallSite) -> (Option<EntityId>, u32) {
        let imported = !cs.qual_root.is_empty();
        let named = self.by_name.get(&(cs.lang, cs.name.clone())).map_or(&[][..], Vec::as_slice);
        let sources = if imported { self.module_files(cs.file, &cs.qual_root) } else { Vec::new() };
        // 名前だけの一致で候補に残すか。値を持つ定数は repo 内から import した時だけ
        // (`fetch()` や npm の同名と、無関係な const fetch を結ばない)。
        let known = named.iter().any(|d| !d.is_const || (!sources.is_empty() && !cs.as_value));
        let unknown = if cs.as_value { R_PENDING_VALUE } else { R_EXTERNAL };
        if cs.is_method && !cs.self_recv {
            return (None, if !known { unknown } else if cs.as_value { R_VALUE } else { R_METHOD });
        }
        let nested_in = cs.qualifier.as_deref().unwrap_or("");
        let mut found: HashSet<EntityId> = if imported {
            let name = cs.qualifier.as_deref().unwrap_or(&cs.name);
            let mut found = HashSet::new();
            let mut seen = HashSet::new();
            for file in sources {
                self.exported_from(file, name, &mut seen, &mut found);
            }
            found
        } else {
            let visible = |d: &&Definition| {
                d.file == cs.file
                    && if cs.self_recv {
                        !cs.caller_container.is_empty() && d.container == cs.caller_container && d.nested_in.is_empty()
                    } else if !nested_in.is_empty() {
                        d.nested_in == nested_in
                    } else {
                        d.nested_in.is_empty() && (d.container.is_empty() || (cs.lang == LANG_SWIFT && d.container == cs.caller_container))
                    }
            };
            named.iter().filter(visible).map(|d| d.id).collect()
        };
        if cs.as_value {
            found.retain(|id| !self.consts.contains(id)); // 設定値を渡しただけの物を callback 候補にしない
        }
        let target = found.iter().next().copied().filter(|_| found.len() == 1);
        // 値の参照先が一意でも実行される保証は無い。call として確定しない。
        let res = match target {
            None if !known => unknown,
            _ if cs.as_value => R_VALUE,
            Some(_) => R_QUALIFIED,
            None => R_AMBIG,
        };
        (target, res)
    }

    /// file が `name` として公開している定義。`export { a as name } from` と `export *` を順にたどる。
    fn exported_from(&self, file: EntityId, name: &str, seen: &mut HashSet<(EntityId, String)>, out: &mut HashSet<EntityId>) {
        if !seen.insert((file, name.to_string())) {
            return;
        }
        let before = out.len();
        let mut top_level = |name: &str, need_export: bool| {
            let defs = self.by_name.get(&(LANG_TS, name.to_string())).map_or(&[][..], Vec::as_slice);
            out.extend(
                defs.iter()
                    .filter(|d| d.file == file && d.container.is_empty() && d.nested_in.is_empty() && (d.exported || !need_export))
                    .map(|d| d.id),
            );
        };
        top_level(name, true);
        let exports = self.exports.get(&file).map_or(&[][..], Vec::as_slice);
        for e in exports.iter().filter(|e| e.exported == name && e.module.is_empty()) {
            top_level(&e.local, false);
        }
        for e in exports.iter().filter(|e| e.exported == name && !e.module.is_empty()) {
            for next in self.module_files(file, &e.module) {
                self.exported_from(next, &e.local, seen, out);
            }
        }
        // 明示の export が `export *` より優先。default は `export *` を通らない。
        if out.len() == before && name != DEFAULT_EXPORT {
            for e in exports.iter().filter(|e| e.exported == STAR_EXPORT) {
                for next in self.module_files(file, &e.module) {
                    self.exported_from(next, name, seen, out);
                }
            }
        }
    }

    fn module_files(&self, from: EntityId, module: &str) -> Vec<EntityId> {
        let Some(parent) = self.paths[&from].parent() else { return Vec::new() };
        let import = if matches!(module, "." | "..") || module.starts_with("./") || module.starts_with("../") {
            parent.join(module)
        } else {
            match parent.ancestors().find_map(|dir| self.aliases.get(dir)).and_then(|a| a.expand(module)) {
                Some(p) => p,
                None => return Vec::new(),
            }
        };
        let mut base = normalize(&import);
        if base.extension().is_some_and(|e| matches!(e.to_str(), Some("js" | "jsx" | "mjs" | "cjs"))) {
            base.set_extension("");
        }
        let declared = PathBuf::from(format!("{}.d", base.display())); // foo.d.ts
        [base.clone(), declared, base.join("index")].iter().find_map(|p| self.ts_files.get(p)).cloned().unwrap_or_default()
    }
}
