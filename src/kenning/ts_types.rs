//! TypeScript の `x.save()` の受け手の型を、ソースに書いてある注釈と `new` だけから求める。
//!
//! 抽出側 (`Types`) は受け手を「起点の型 + 1 段ずつの手順」(`Recv`) にし、class / interface の member の型を
//! member 表の行にする。解決側 (`Definitions::receiver_target`) が import と継承をたどって定義 1 つに絞る。
//! どこかの段で決められなければ確定しない。`instanceof` や型ガードで狭まりうる式も確定しない。

use super::*;

/// 型そのものの行 (公開かどうかの変化も再解決のきっかけにする) と、継承元の行。
const TYPE_ROW: &str = ":type";
const BASE_ROW: &str = ":extends";
const STATIC_ROW: &str = "static ";
/// `Recv::via_fn` に入れる印: 起点は型ではなく、関数 `ty` の戻り値。
const FROM_CALL: &str = "()";
const THIS_TYPE: &str = "this";
const PROMISE: &str = "Promise";
const ARRAY: &str = "Array";
/// 第 1 引数の callback に要素を渡す配列の method と、要素 / 同じ型の配列を返す method。
const ELEMENT_CALLBACKS: &[&str] = &["map", "forEach", "filter", "some", "every", "find", "findIndex", "flatMap"];
const RETURNS_ELEMENT: &[&str] = &["pop", "shift", "at"];
const RETURNS_ARRAY: &[&str] = &["slice", "reverse", "sort"];
/// `Recv::chain` の手順: 継承元へ / `await` / 要素を取る / 起点の型を `T[]`・`Promise<T>` にする。他は `f:<property>` と `m:<method>` (の戻り値)。
const STEP_BASE: &str = "^";
const STEP_AWAIT: &str = "?";
const STEP_ELEMENT: &str = "e";
const STEP_IN_ARRAY: &str = "[]";
const STEP_IN_PROMISE: &str = "<>";
const MAX_DEPTH: usize = 16;

pub(super) fn member_row(name: &str, is_static: bool, call: bool) -> String {
    format!("{}{name}{}", if is_static { STATIC_ROW } else { "" }, if call { FROM_CALL } else { "" })
}

fn has_token(node: Node<'_>, token: &str) -> bool {
    (0..node.child_count()).any(|i| node.child(i as u32).is_some_and(|n| n.kind() == token))
}

/// file 直下の宣言か (`export` 付きを含む)。
fn at_top_level(node: Node<'_>) -> bool {
    let parent = node.parent().filter(|p| p.kind() != "export_statement").or_else(|| node.parent()?.parent());
    parent.is_some_and(|p| p.kind() == "program")
}

/// 型の分かる物 1 つ (class の member・関数の戻り値・file 直下の変数)。注釈が無ければ初期値から。
struct Slot<'t> {
    owner: String,
    name: String,
    ty: Option<Node<'t>>,
    value: Option<Node<'t>>,
}

/// 1 file 分の材料。木を 1 周しながら集め、全部そろってから型を求める。
#[derive(Default)]
pub(super) struct Types<'t, 's> {
    /// 名前 → (見える範囲, 束縛した node)。
    bound: HashMap<&'s str, Vec<(Span, Node<'t>)>>,
    /// file 直下の class。値としても型としても使える名前。
    classes: HashSet<&'s str>,
    /// 型引数と、file 直下でない型。同じ綴りの import や class と区別できないので使わない。
    opaque: HashSet<&'s str>,
    /// 型ガードや `instanceof` に掛けられた式の綴り → 効きうる範囲。注釈より狭い型になりうる。
    guarded: HashMap<&'s str, Vec<Span>>,
    slots: Vec<Slot<'t>>,
}

impl<'t, 's> Types<'t, 's> {
    pub(super) fn visit(&mut self, node: Node<'t>, src: &'s str) {
        for (name, span) in bindings(node, src, LANG_TS) {
            self.bound.entry(name).or_default().push((span, node));
        }
        match node.kind() {
            "type_parameter" => self.opaque.extend(field(node, "name").or_else(|| node.named_child(0)).map(|n| text(n, src))),
            "infer_type" | "mapped_type_clause" => self.opaque.extend(node.named_child(0).map(|n| text(n, src))),
            "class_declaration" | "abstract_class_declaration" | "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                self.type_declaration(node, src);
            }
            "function_declaration" | "function_signature" | "generator_function_declaration" | "internal_module" => {
                let Some(name) = field(node, "name") else { return };
                if at_top_level(node) {
                    self.slot("", member_row(text(name, src), false, true), field(node, "return_type"), None);
                } else if let Some(span) = node.parent().and_then(block_span) {
                    self.bound.entry(text(name, src)).or_default().push((span, node));
                }
            }
            "variable_declarator" if node.parent().is_some_and(at_top_level) => {
                let Some(name) = field(node, "name").filter(|n| n.kind() == "identifier") else { return };
                let value = field(node, "value");
                if let Some(f) = value.filter(|v| matches!(v.kind(), "arrow_function" | "function_expression")) {
                    if field(node, "type").is_none() {
                        self.slot("", member_row(text(name, src), false, true), field(f, "return_type"), None);
                    }
                } else {
                    self.slot("", text(name, src).into(), field(node, "type"), value);
                }
            }
            "binary_expression" => match field(node, "operator").map(|op| text(op, src)) {
                Some("instanceof") => self.guard(field(node, "left"), src),
                Some("in") => self.guard(field(node, "right"), src),
                _ => {}
            },
            "member_expression" if field(node, "property").is_some_and(|p| text(p, src) == "constructor") => {
                self.guard(field(node, "object"), src);
            }
            "call_expression" if may_narrow(node, src) => {
                for arg in field(node, "arguments").into_iter().flat_map(children) {
                    self.guard(Some(arg), src);
                }
            }
            _ => {}
        }
    }

    fn guard(&mut self, node: Option<Node<'t>>, src: &'s str) {
        if let Some(n) = node.and_then(unwrapped) {
            self.guarded.entry(text(n, src)).or_default().push(outermost_function(n));
        }
    }

    fn slot(&mut self, owner: &str, name: String, ty: Option<Node<'t>>, value: Option<Node<'t>>) {
        self.slots.push(Slot { owner: owner.into(), name, ty, value });
    }

    fn type_declaration(&mut self, node: Node<'t>, src: &'s str) {
        let Some(name) = field(node, "name").map(|n| text(n, src)) else { return };
        if !at_top_level(node) {
            self.opaque.insert(name);
            if let Some(span) = node.parent().and_then(block_span) {
                self.bound.entry(name).or_default().push((span, node));
            }
            return;
        }
        if !matches!(node.kind(), "class_declaration" | "abstract_class_declaration" | "interface_declaration") {
            return;
        }
        if node.kind() != "interface_declaration" {
            self.classes.insert(name);
        }
        self.slot(name, TYPE_ROW.into(), None, None);
        for part in children(node) {
            let clauses = if part.kind() == "class_heritage" { children(part) } else { vec![part] };
            for clause in clauses {
                let mut cursor = clause.walk();
                let bases: Vec<_> = match clause.kind() {
                    "extends_clause" => clause.children_by_field_name("value", &mut cursor).collect(),
                    "extends_type_clause" => clause.children_by_field_name("type", &mut cursor).collect(),
                    _ => continue,
                };
                for base in bases {
                    self.slot(name, BASE_ROW.into(), Some(base), None);
                }
            }
        }
        for member in field(node, "body").into_iter().flat_map(children) {
            self.member(name, member, src);
        }
    }

    fn member(&mut self, owner: &str, node: Node<'t>, src: &'s str) {
        let Some(name) = field(node, "name").filter(|n| n.kind() != "computed_property_name") else { return };
        let name = text(name, src).trim_matches(['"', '\'']);
        let is_static = has_token(node, "static");
        match node.kind() {
            "public_field_definition" | "property_signature" => {
                self.slot(owner, member_row(name, is_static, false), field(node, "type"), field(node, "value"));
            }
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                if has_token(node, "get") {
                    self.slot(owner, member_row(name, is_static, false), field(node, "return_type"), None);
                } else if let Some(ty) = field(node, "return_type") {
                    self.slot(owner, member_row(name, is_static, true), Some(ty), None);
                }
                // `constructor(private repo: Repo)` は property の宣言を兼ねる
                for p in field(node, "parameters").filter(|_| name == "constructor").into_iter().flat_map(children) {
                    let is_property = children(p).iter().any(|c| matches!(c.kind(), "accessibility_modifier" | "override_modifier")) || has_token(p, "readonly");
                    if let Some(name) = field(p, "pattern").filter(|n| is_property && n.kind() == "identifier") {
                        self.slot(owner, member_row(text(name, src), false, false), field(p, "type"), field(p, "value"));
                    }
                }
            }
            _ => {}
        }
    }
}

/// 絞り込みは関数の外に出ない (中の関数には及ぶ)。関数の外なら file 全体。
fn outermost_function(node: Node<'_>) -> Span {
    let (mut cur, mut span) = (node, None);
    while let Some(p) = cur.parent() {
        cur = p;
        if matches!(cur.kind(), "arrow_function" | "function_expression" | "function_declaration" | "generator_function" | "generator_function_declaration" | "method_definition") {
            span = Some(cur.byte_range());
        }
    }
    span.unwrap_or(cur.byte_range())
}

/// 引数の型を狭めうる呼び出しか: 条件の中 (`if (isFoo(x))`)、`const ok = isFoo(x)`、`assertFoo(x)`。
fn may_narrow(call: Node<'_>, src: &str) -> bool {
    let Some(callee) = field(call, "function") else { return false };
    let name = text(if callee.kind() == "member_expression" { field(callee, "property").unwrap_or(callee) } else { callee }, src);
    let mut cur = call;
    while let Some(p) = cur.parent() {
        match p.kind() {
            "parenthesized_expression" | "unary_expression" => cur = p,
            "binary_expression" if field(p, "operator").is_some_and(|op| matches!(op.kind(), "&&" | "||" | "==" | "===" | "!=" | "!==")) => return true,
            "if_statement" | "while_statement" | "do_statement" | "for_statement" | "switch_case" => return true,
            "ternary_expression" => return field(p, "condition") == Some(cur),
            "variable_declarator" => return name.starts_with("is"),
            "expression_statement" => return name.starts_with("assert"),
            _ => return false,
        }
    }
    false
}

/// 集め終わった材料から型を求める。
pub(super) struct Inference<'a, 't, 's> {
    pub(super) types: &'a Types<'t, 's>,
    pub(super) imports: &'a HashMap<String, (String, String)>,
    pub(super) src: &'s str,
}

impl<'t> Inference<'_, 't, '_> {
    /// `a.b.save()` の a.b。
    pub(super) fn receiver(&self, node: Node<'t>) -> Recv {
        self.expr(node, 0).unwrap_or_default()
    }

    /// member 表に載せる行。
    pub(super) fn fields(&self) -> Vec<RawField> {
        let rows: Vec<RawField> = self
            .types
            .slots
            .iter()
            .map(|s| {
                let ty = match (s.ty, s.value) {
                    (Some(ty), _) => self.type_ref(ty),
                    (None, Some(value)) => {
                        let plain = self.expr(value, 0).filter(|r| r.chain.is_empty() && r.via_fn.is_empty() && !r.via_try);
                        plain.map(|r| TyRef { name: r.ty, root: r.root, ..Default::default() })
                    }
                    (None, None) => None,
                };
                RawField { strukt: s.owner.clone(), name: s.name.clone(), ty: ty.unwrap_or_default() }
            })
            .collect();
        // 型の分からない member も、継承元の同名を隠すので残す。戻り値と file 直下の変数は、分かる物と重なる時だけ要る。
        let known: HashSet<(&str, &str)> = rows.iter().filter(|r| !r.ty.name.is_empty()).map(|r| (r.strukt.as_str(), r.name.as_str())).collect();
        let needed: Vec<bool> = rows
            .iter()
            .map(|r| known.contains(&(r.strukt.as_str(), r.name.as_str())) || (!r.strukt.is_empty() && !r.name.ends_with(FROM_CALL)))
            .collect();
        rows.into_iter().zip(needed).filter(|(_, keep)| *keep).map(|(r, _)| r).collect()
    }

    /// 型の名前 → (元の名前, module)。
    fn named(&self, name: &str) -> Option<(String, String)> {
        if self.types.opaque.contains(name) {
            return None;
        }
        Some(self.imports.get(name).cloned().unwrap_or_else(|| (name.into(), String::new())))
    }

    fn type_ref(&self, node: Node<'t>) -> Option<TyRef> {
        match node.kind() {
            "type_annotation" | "parenthesized_type" => self.type_ref(node.named_child(0)?),
            "type_identifier" | "identifier" => {
                let (name, root) = self.named(text(node, self.src))?;
                Some(TyRef { name, root, ..Default::default() })
            }
            "this_type" | "this" => Some(TyRef { name: THIS_TYPE.into(), ..Default::default() }),
            "generic_type" => {
                let name = field(node, "name")?;
                let mut ty = self.type_ref(name)?;
                if ty.root.is_empty() && matches!(ty.name.as_str(), PROMISE | ARRAY | "ReadonlyArray") {
                    let wrapper = if ty.name == PROMISE { PROMISE } else { ARRAY };
                    ty = self.wrapped(wrapper, field(node, "type_arguments")?.named_child(0)?)?;
                }
                Some(ty)
            }
            "array_type" => self.wrapped(ARRAY, node.named_child(0)?),
            "readonly_type" => self.type_ref(node.named_child(0)?),
            // `Repo | undefined` は、呼べた時点で Repo
            "union_type" => {
                let mut parts = children(node).into_iter().filter(|n| !matches!(text(*n, self.src), "undefined" | "null"));
                let only = parts.next()?;
                if parts.next().is_some() { None } else { self.type_ref(only) }
            }
            _ => None,
        }
    }

    /// `Promise<T>` / `T[]`。二重の入れ子は扱わない。
    fn wrapped(&self, wrapper: &str, inner: Node<'t>) -> Option<TyRef> {
        let arg = self.type_ref(inner).filter(|t| t.arg.is_empty())?;
        Some(TyRef { name: wrapper.into(), arg: arg.name, arg_root: arg.root, ..Default::default() })
    }

    fn annotated(&self, node: Node<'t>) -> Option<Recv> {
        let ty = self.type_ref(node).filter(|t| t.name != THIS_TYPE && t.arg != THIS_TYPE)?;
        if ty.arg.is_empty() {
            return Some(Recv { ty: ty.name, root: ty.root, ..Default::default() });
        }
        let wrap = if ty.name == PROMISE { STEP_IN_PROMISE } else { STEP_IN_ARRAY };
        Some(Recv { ty: ty.arg, root: ty.arg_root, chain: wrap.into(), ..Default::default() })
    }

    /// `xs.map(x => …)` / `for (const x of xs)` の x なら xs。
    fn iterated(&self, binding: Node<'t>) -> Option<Node<'t>> {
        if binding.kind() == "for_in_statement" {
            let of = field(binding, "operator").is_some_and(|op| op.kind() == "of") && !has_token(binding, "await");
            return field(binding, "right").filter(|_| of && field(binding, "left").is_some_and(|n| n.kind() == "identifier"));
        }
        let function = if binding.kind() == "arrow_function" {
            binding
        } else {
            let params = binding.parent().filter(|p| p.named_child(0) == Some(binding) && field(binding, "value").is_none())?;
            params.parent().filter(|f| matches!(f.kind(), "arrow_function" | "function_expression"))?
        };
        let args = function.parent().filter(|a| a.kind() == "arguments" && a.named_child(0) == Some(function))?;
        let callee = field(args.parent()?, "function").filter(|c| c.kind() == "member_expression")?;
        let method = text(field(callee, "property")?, self.src);
        field(callee, "object").filter(|_| ELEMENT_CALLBACKS.contains(&method))
    }

    /// 式の位置から見える、一番内側の束縛。
    fn binding(&self, name: &str, at: usize) -> Binding<'t> {
        let Some(all) = self.types.bound.get(name) else { return Binding::None };
        let visible = || all.iter().filter(|(span, _)| span.contains(&at));
        let Some(inner) = visible().map(|(span, _)| span.len()).min() else { return Binding::None };
        let mut nodes = visible().filter(|(span, _)| span.len() == inner);
        match (nodes.next(), nodes.next()) {
            (Some((_, node)), None) => Binding::One(*node),
            _ => Binding::Unclear,
        }
    }

    /// class・import した値・関数の名前。局所の束縛に隠れていない時だけ。
    fn free_name(&self, node: Node<'t>) -> Option<(String, String)> {
        let name = text(node, self.src);
        match self.binding(name, node.start_byte()) {
            Binding::None => Some(self.imports.get(name).cloned().unwrap_or_else(|| (name.into(), String::new()))),
            _ => None,
        }
    }

    fn expr(&self, node: Node<'t>, depth: usize) -> Option<Recv> {
        let guarded = self.types.guarded.get(text(node, self.src));
        if depth > MAX_DEPTH || guarded.is_some_and(|spans| spans.iter().any(|s| s.contains(&node.start_byte()))) {
            return None;
        }
        let step = |inner: Node<'t>, step: String| {
            let mut r = self.expr(inner, depth + 1)?;
            r.chain = if r.chain.is_empty() { step } else { format!("{} {step}", r.chain) };
            Some(r)
        };
        match node.kind() {
            "parenthesized_expression" | "non_null_expression" | "satisfies_expression" => self.expr(node.named_child(0)?, depth + 1),
            "as_expression" => self.annotated(node.named_child(1)?),
            "this" | "super" => {
                let (class, is_static) = this_class(node, self.src)?;
                let name = text(field(class, "name")?, self.src);
                if self.types.opaque.contains(name) {
                    return None;
                }
                let chain = if node.kind() == "super" { STEP_BASE.into() } else { String::new() };
                Some(Recv { ty: name.into(), via_try: is_static, chain, ..Default::default() })
            }
            "identifier" => match self.binding(text(node, self.src), node.start_byte()) {
                Binding::One(b) => match (field(b, "type"), field(b, "value")) {
                    (None, _) if self.iterated(b).is_some() => step(self.iterated(b)?, STEP_ELEMENT.into()),
                    _ if !matches!(b.kind(), "required_parameter" | "optional_parameter" | "variable_declarator") => None,
                    _ if field(b, "pattern").or_else(|| field(b, "name")).is_none_or(|n| n.kind() != "identifier") => None,
                    (Some(ty), _) => self.annotated(ty),
                    (None, Some(value)) => self.expr(value, depth + 1),
                    (None, None) => None,
                },
                Binding::Unclear => None,
                Binding::None => {
                    let name = text(node, self.src);
                    let (ty, root) = self.free_name(node)?;
                    (!root.is_empty() || self.types.classes.contains(name)).then(|| Recv { ty, root, via_try: true, ..Default::default() })
                }
            },
            "new_expression" => {
                let class = field(node, "constructor").filter(|n| n.kind() == "identifier")?;
                let (ty, root) = self.free_name(class).filter(|_| !self.types.opaque.contains(text(class, self.src)))?;
                Some(Recv { ty, root, ..Default::default() })
            }
            "member_expression" => step(field(node, "object")?, format!("f:{}", text(field(node, "property")?, self.src))),
            "subscript_expression" if field(node, "index")?.kind() == "number" => step(field(node, "object")?, STEP_ELEMENT.into()),
            "await_expression" => step(node.named_child(0)?, STEP_AWAIT.into()),
            "call_expression" => {
                let callee = unwrapped(field(node, "function")?)?;
                match callee.kind() {
                    "member_expression" => step(field(callee, "object")?, format!("m:{}", text(field(callee, "property")?, self.src))),
                    "identifier" => {
                        let (ty, root) = self.free_name(callee)?;
                        Some(Recv { ty, root, via_fn: FROM_CALL.into(), ..Default::default() })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

enum Binding<'t> {
    None,
    One(Node<'t>),
    Unclear,
}

/// 索引の中の class / interface 1 つ。
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct TypeAt {
    file: EntityId,
    name: String,
}

/// 受け手をたどっている途中の値。
enum Typed {
    /// 型と、class そのもの (static 側) か。
    Of(TypeAt, bool),
    /// `await` すると中身の型になる。
    Promise(Option<TypeAt>),
    Array(Option<TypeAt>),
}

pub(super) type TypeCache = HashMap<(EntityId, String, String), Option<TypeAt>>;
/// 型の名前 (file 直下の関数と変数は空) → 行の名前 → 宣言された型。
pub(super) type Members = HashMap<String, HashMap<String, Vec<TyRef>>>;

/// 1 file 分の member 表。編集のたびに全 file 分を読まないよう、要る file だけ引く。
fn load_members(table: &Table, file: EntityId) -> Members {
    let mut out = Members::new();
    for id in table.all().where_ref("file", file).find().unwrap_or_default() {
        let f = table.entity(id);
        let ty = TyRef { name: txt(f.get("ty")), root: txt(f.get("root")), arg: txt(f.get("arg")), arg_root: txt(f.get("arg_root")) };
        out.entry(txt(f.get("strukt"))).or_default().entry(txt(f.get("name"))).or_default().push(ty);
    }
    out
}

/// 変更/削除された file の member を消す。
pub(crate) fn purge_members(table: &Table, file: EntityId) {
    for id in table.all().where_ref("file", file).find().unwrap_or_default() {
        table.entity(id).delete().unwrap();
    }
}

/// file が外に見せている型の形 (member の型・継承・公開名)。これが変わらない編集は、他の file の受け手の型を変えない。
pub(crate) fn type_shape(members: &Table, exports: &Table, files: &Table, file: EntityId, out: &mut std::collections::BTreeSet<String>) {
    let path = txt(files.entity(file).get("path"));
    for (table, columns) in [(members, &["strukt", "name", "ty", "root", "arg", "arg_root"][..]), (exports, &["exported", "local", "module"][..])] {
        for id in table.all().where_ref("file", file).find().unwrap_or_default() {
            let row: Vec<String> = columns.iter().map(|c| txt(table.entity(id).get(c))).collect();
            out.insert(format!("{path}\t{}", row.join("\t")));
        }
    }
}

impl Definitions<'_> {
    /// `x.save()` の x の型から save の定義を 1 つに絞る。
    pub(super) fn receiver_target(&self, cs: &CallSite) -> Option<EntityId> {
        let r = &cs.recv;
        if r.ty.is_empty() {
            return None;
        }
        let mut at = if r.via_fn == FROM_CALL {
            let (file, name) = self.value_named(cs.file, &r.ty, &r.root)?;
            self.row_value(file, "", &member_row(&name, false, true), None)?
        } else if let Some(t) = self.type_named(cs.file, &r.ty, &r.root) {
            Typed::Of(t, r.via_try)
        } else if r.via_try {
            // import した `export const repo = new Repo()`
            let (file, name) = self.value_named(cs.file, &r.ty, &r.root)?;
            self.row_value(file, "", &name, None)?
        } else {
            return None;
        };
        for step in r.chain.split_whitespace() {
            at = match (at, step) {
                (Typed::Promise(inner), STEP_AWAIT) => Typed::Of(inner?, false),
                (at, STEP_AWAIT) => at,
                (Typed::Of(t, false), STEP_IN_ARRAY) => Typed::Array(Some(t)),
                (Typed::Of(t, false), STEP_IN_PROMISE) => Typed::Promise(Some(t)),
                (Typed::Of(t, is_static), STEP_BASE) => Typed::Of(self.only_base(&t)?, is_static),
                (Typed::Of(t, is_static), _) => {
                    let (name, call) = step.strip_prefix("m:").map(|n| (n, true)).or_else(|| Some((step.strip_prefix("f:")?, false)))?;
                    self.member_value(&t, name, is_static, call)?
                }
                (Typed::Array(inner), STEP_ELEMENT) => Typed::Of(inner?, false),
                (Typed::Array(inner), _) => match step.strip_prefix("m:")? {
                    m if RETURNS_ELEMENT.contains(&m) => Typed::Of(inner?, false),
                    m if RETURNS_ARRAY.contains(&m) => Typed::Array(inner),
                    _ => return None,
                },
                (Typed::Promise(_), _) => return None,
            };
        }
        let Typed::Of(t, is_static) = at else { return None };
        self.method_of(&t, &cs.name, is_static, 0)
    }

    fn members_of(&self, file: EntityId) -> std::rc::Rc<Members> {
        let load = || std::rc::Rc::new(self.member_t.as_ref().map(|t| load_members(t, file)).unwrap_or_default());
        self.members.borrow_mut().entry(file).or_insert_with(load).clone()
    }

    pub(super) fn place(&self, id: EntityId) -> (EntityId, String) {
        let s = self.syms.entity(id);
        (ref_of(s.get("file")), txt(s.get("name")))
    }

    pub(super) fn line(&self, id: EntityId) -> u32 {
        num(self.syms.entity(id).get("line"))
    }

    fn is_static(&self, id: EntityId) -> bool {
        let sig = txt(self.syms.entity(id).get("sig"));
        sig.split(['(', '=', ':']).next().unwrap_or("").split_whitespace().any(|w| w == "static")
    }

    fn type_named(&self, file: EntityId, name: &str, module: &str) -> Option<TypeAt> {
        let key = (file, name.to_string(), module.to_string());
        if let Some(hit) = self.type_cache.borrow().get(&key) {
            return hit.clone();
        }
        let found = self.find_type(file, name, module);
        self.type_cache.borrow_mut().insert(key, found.clone());
        found
    }

    fn find_type(&self, file: EntityId, name: &str, module: &str) -> Option<TypeAt> {
        let at = if module.is_empty() {
            TypeAt { file, name: name.into() }
        } else {
            let (file, name) = self.exported_one(&self.types, file, name, module)?;
            TypeAt { file, name }
        };
        // 同じ file に同名の型が 2 つ (宣言の併合・関数の中の class) あれば、どちらの member か決められない。
        let same = self.types.get(&(LANG_TS, at.name.clone()))?.iter().filter(|d| d.file == at.file).count();
        (same == 1 && self.members_of(at.file).get(&at.name)?.contains_key(TYPE_ROW)).then_some(at)
    }

    fn value_named(&self, file: EntityId, name: &str, module: &str) -> Option<(EntityId, String)> {
        if module.is_empty() { Some((file, name.into())) } else { self.exported_one(&self.by_name, file, name, module) }
    }

    fn exported_one(&self, space: &ByName, from: EntityId, name: &str, module: &str) -> Option<(EntityId, String)> {
        let (mut seen, mut found) = (HashSet::new(), HashSet::new());
        for file in self.module_files(from, module) {
            self.exported_from(space, file, name, &mut seen, &mut found);
        }
        // overload は同じ名前の定義が並ぶ
        let places: HashSet<(EntityId, String)> = found.into_iter().map(|id| self.place(id)).collect();
        let mut places = places.into_iter();
        places.next().filter(|_| places.next().is_none())
    }

    /// 宣言された型 1 つ。同じ名前の宣言が複数 (overload) なら、全部が同じ型の時だけ。
    fn row_value(&self, file: EntityId, owner: &str, row: &str, this: Option<(&TypeAt, bool)>) -> Option<Typed> {
        let members = self.members_of(file);
        let rows = members.get(owner)?.get(row)?;
        let ty = rows.first().filter(|first| !first.name.is_empty() && rows.iter().all(|r| r == *first))?;
        if ty.name == THIS_TYPE {
            return this.map(|(t, is_static)| Typed::Of(t.clone(), is_static));
        }
        if !ty.arg.is_empty() {
            let inner = if ty.arg == THIS_TYPE { this.map(|(t, _)| t.clone()) } else { self.type_named(file, &ty.arg, &ty.arg_root) };
            return Some(if ty.name == PROMISE { Typed::Promise(inner) } else { Typed::Array(inner) });
        }
        self.type_named(file, &ty.name, &ty.root).map(|t| Typed::Of(t, false))
    }

    fn only_base(&self, t: &TypeAt) -> Option<TypeAt> {
        let members = self.members_of(t.file);
        let [base] = members.get(&t.name)?.get(BASE_ROW)?.as_slice() else { return None };
        self.type_named(t.file, &base.name, &base.root)
    }

    fn own_methods<'a>(&'a self, t: &'a TypeAt, name: &str, is_static: bool) -> impl Iterator<Item = &'a Definition> {
        let named = self.by_name.get(&(LANG_TS, name.to_string())).map_or(&[][..], Vec::as_slice);
        named.iter().filter(move |d| d.file == t.file && d.container == t.name && d.nested_in.is_empty() && self.is_static(d.id) == is_static)
    }

    fn has_property(&self, t: &TypeAt, name: &str, is_static: bool) -> bool {
        self.members_of(t.file).get(&t.name).is_some_and(|m| m.contains_key(&member_row(name, is_static, false)))
    }

    /// `t.name` (property) か `t.name()` (戻り値) の型。継承元までたどり、最初に宣言した所で決める。
    fn member_value(&self, t: &TypeAt, name: &str, is_static: bool, call: bool) -> Option<Typed> {
        let mut cur = t.clone();
        for _ in 0..MAX_DEPTH {
            let declared = self.has_property(&cur, name, is_static) || self.own_methods(&cur, name, is_static).next().is_some();
            if declared {
                return self.row_value(cur.file, &cur.name, &member_row(name, is_static, call), Some((t, is_static)));
            }
            cur = self.only_base(&cur)?;
        }
        None
    }

    fn method_of(&self, t: &TypeAt, name: &str, is_static: bool, depth: usize) -> Option<EntityId> {
        if depth > MAX_DEPTH {
            return None;
        }
        // overload なら最後 = 実装
        if let Some(d) = self.own_methods(t, name, is_static).max_by_key(|d| self.line(d.id)) {
            return Some(d.id);
        }
        if self.has_property(t, name, is_static) {
            return None;
        }
        // interface は複数を継承できる。型の分からない継承元が混ざれば決めない。
        let members = self.members_of(t.file);
        let bases = members.get(&t.name)?.get(BASE_ROW)?;
        let bases: Option<Vec<TypeAt>> = bases.iter().map(|b| self.type_named(t.file, &b.name, &b.root)).collect();
        let found: HashSet<EntityId> = bases?.iter().filter_map(|b| self.method_of(b, name, is_static, depth + 1)).collect();
        found.iter().next().copied().filter(|_| found.len() == 1)
    }
}
