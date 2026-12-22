//! Preprocessing of the player script: find the body of the outer wrapper function, drop
//! side-effect expression statements, find the `n`/`sig` candidate functions by structural
//! pattern and append `_result.n = …; _result.sig = …` to the script (plan [J2] steps 2–4).
//!
//! **Source and license.** The pattern logic was ported to Rust from yt-dlp's `ejs` project
//! (<https://github.com/yt-dlp/ejs>, commit `cd4e87f`, 13.03.2026):
//! `src/yt/solver/solvers.ts` (`preprocessPlayer`, `modifyPlayer`, `getSolutions`, `makeSolver`,
//! `multiTry`), `src/yt/solver/nsig.ts` (`extract`, `createSolver`), `src/yt/solver/setup.ts` and
//! `src/utils.ts` (`matchesStructure`); `findPrototypeHelpers` and the newer `setup.ts` from ejs
//! main (08.12.2026). ejs is in the public domain under **The Unlicense**; we
//! wrote the code, and the JS templates (environment shim, solver wrappers) are kept behaving the
//! same as in ejs so they give the same result. When YouTube changes the script and ejs is
//! updated, the change is ported here.
//!
//! **Where we deliberately differ from ejs:** ejs modifies the tree and regenerates the whole
//! script (astring). We only read the tree; we put `;` in place of the dropped statements and
//! insert the additions as text before the wrapper's closing brace (using source spans). The
//! result is semantically the same; since the remaining code is preserved byte for byte, we avoid
//! possible generator bugs and regenerating ~3 MB.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentOperator, AssignmentTarget, Expression, FunctionBody,
    Statement,
};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};

/// Preprocessed player: the body to run in QuickJS like `Function("_result", code)`.
#[derive(Debug, Clone)]
pub struct Preprocessed {
    /// Code to run (the body of a function with a `_result` parameter).
    pub code: String,
    /// Names of the candidate functions found (with their source text).
    pub candidates: Vec<String>,
}

/// ejs `setup.ts`: browser environment shim (QuickJS has no `URL`; the plain `location` branch runs).
const SETUP: &str = r#"if (typeof globalThis.XMLHttpRequest === "undefined") {
    globalThis.XMLHttpRequest = { prototype: {} };
}
if (typeof URL === "undefined") {
    globalThis.location = {
        hash: "",
        host: "www.youtube.com",
        hostname: "www.youtube.com",
        href: "https://www.youtube.com/watch?v=yt-dlp-wins",
        origin: "https://www.youtube.com",
        password: "",
        pathname: "/watch",
        port: "",
        protocol: "https:",
        search: "?v=yt-dlp-wins",
        username: "",
    };
} else {
    globalThis.location = new URL("https://www.youtube.com/watch?v=yt-dlp-wins");
}
if (typeof globalThis.document === "undefined") {
    globalThis.document = Object.create(null);
}
if (typeof globalThis.navigator === "undefined") {
    globalThis.navigator = Object.create(null);
}
if (typeof globalThis.self === "undefined") {
    globalThis.self = globalThis;
}
if (typeof globalThis.window === "undefined") {
    globalThis.window = globalThis;
}
globalThis.window.location = globalThis.location;
"#;

/// ejs `nsig.ts` `createSolver`: the candidate function builds a URL object (`s` = signature),
/// sets `n`, calls the first "transform" method on the prototype and reads the solved `s`/`n`.
fn solver_template(name: &str) -> String {
    format!(
        r#"({{sig, n}}) => {{
  const url = ({name})("https://youtube.com/watch?v=yt-dlp-wins", "s", sig ? encodeURIComponent(sig) : undefined);
  url.set("n", n);
  const proto = Object.getPrototypeOf(url);
  const keys = Object.keys(proto).concat(Object.getOwnPropertyNames(proto));
  for (const key of keys) {{
    if (!["constructor", "set", "get", "clone"].includes(key)) {{
      url[key]();
      break;
    }}
  }}
  const s = url.get("s");
  return {{
    sig: s ? decodeURIComponent(s) : null,
    n: url.get("n") ?? null,
  }};
}}"#
    )
}

/// ejs `solvers.ts` `multiTry` + `makeSolver`: every candidate is tried; at least one must give a
/// result and all results must be the same.
fn multi_try(candidates: &[String], kind: &str) -> String {
    let generators: Vec<String> = candidates
        .iter()
        .map(|name| format!("({kind}) => ({})({{{kind}}}).{kind}", solver_template(name)))
        .collect();
    format!(
        r#"(_input) => {{
  const _results = new Set();
  const errors = [];
  for (const _generator of [{}]) {{
    try {{
      _results.add(_generator(_input));
    }} catch (e) {{
      errors.push(e);
    }}
  }}
  if (!_results.size) {{
    throw `no solutions: ${{errors.join(", ")}}`;
  }}
  if (_results.size !== 1) {{
    throw `invalid solutions: ${{[..._results].map(x => JSON.stringify(x)).join(", ")}}`;
  }}
  return _results.values().next().value;
}}"#,
        generators.join(",\n")
    )
}

/// Preprocesses the player script. Returns an error if no candidate is found (in ejs the solvers
/// then throw "no solutions" whenever called; we say so up front).
pub fn preprocess(script: &str) -> Result<Preprocessed, String> {
    let allocator = Allocator::default();
    // Like meriyah: parentheses are not nodes in the tree (for the `(function(){…}).call(this)` pattern).
    let options = ParseOptions {
        preserve_parens: false,
        ..ParseOptions::default()
    };
    let result = Parser::new(&allocator, script, SourceType::script())
        .with_options(options)
        .parse();
    if result.fatal_error {
        let first = result
            .diagnostics
            .first()
            .map(|d| d.to_string())
            .unwrap_or_default();
        return Err(format!("could not parse player script: {first}"));
    }
    let body = wrapper_body(&result.program.body)?;
    let helpers = prototype_helpers(&body.statements);
    let mut skipped = Vec::<Span>::new();
    let mut candidates = Vec::new();
    let mut statements = body.statements.iter();
    if result.program.body.len() == 2 {
        // `var window = this;` is skipped (ejs: `block.body.splice(0, 1)`).
        if let Some(first) = statements.next() {
            skipped.push(first.span());
        }
    }
    for statement in statements {
        if !keep(statement, &helpers) {
            skipped.push(statement.span());
            continue;
        }
        if let Some(name) = candidate_name(statement) {
            candidates.push(name.source_text(script).to_owned());
        }
    }
    if candidates.is_empty() {
        return Err("no n/sig candidate function found (pattern did not match)".into());
    }

    let closing = body.span.end as usize - 1;
    if script.as_bytes().get(closing) != Some(&b'}') {
        return Err("closing brace of the wrapper body not found".into());
    }
    let suffix = format!(
        "\n;_result.n = {};\n_result.sig = {};\n",
        multi_try(&candidates, "n"),
        multi_try(&candidates, "sig")
    );
    let mut code = String::with_capacity(SETUP.len() + script.len() + suffix.len());
    code.push_str(SETUP);
    let mut position = 0usize;
    for a in &skipped {
        code.push_str(&script[position..a.start as usize]);
        code.push(';');
        position = a.end as usize;
    }
    code.push_str(&script[position..closing]);
    code.push_str(&suffix);
    code.push_str(&script[closing..]);
    Ok(Preprocessed { code, candidates })
}

/// ejs `modifyPlayer`: two known outer structures.
/// 1 statement: `(function(){…}).call(this)` (tv players);
/// 2 statements: `var _yt_player={};(function(g){var window=this;…})(_yt_player)`.
fn wrapper_body<'a, 'b>(body: &'b [Statement<'a>]) -> Result<&'b FunctionBody<'a>, String> {
    let callee = |c: Option<&'b Statement<'a>>| match c {
        Some(Statement::ExpressionStatement(e)) => match &e.expression {
            Expression::CallExpression(c) => Some(&c.callee),
            _ => None,
        },
        _ => None,
    };
    let function = match body.len() {
        1 => match callee(body.first()) {
            Some(Expression::StaticMemberExpression(m)) => Some(&m.object),
            Some(Expression::ComputedMemberExpression(m)) => Some(&m.object),
            Some(Expression::PrivateFieldExpression(m)) => Some(&m.object),
            _ => None,
        },
        2 => callee(body.get(1)),
        _ => None,
    };
    match function {
        Some(Expression::FunctionExpression(f)) => f
            .body
            .as_deref()
            .ok_or_else(|| "the wrapper has no body".to_owned()),
        _ => Err(format!(
            "unexpected script structure ({} top-level statements)",
            body.len()
        )),
    }
}

/// ejs `modifyPlayer` filter: of the expression statements only assignments, literals and calls of
/// a prototype helper ([`prototype_helpers`]) remain.
fn keep(c: &Statement, helpers: &[Path]) -> bool {
    match c {
        Statement::ExpressionStatement(e) => match &e.expression {
            Expression::CallExpression(call) => helpers.iter().any(|h| h.matches(&call.callee)),
            other => matches!(
                other,
                Expression::AssignmentExpression(_)
                    | Expression::StringLiteral(_)
                    | Expression::NumericLiteral(_)
                    | Expression::BooleanLiteral(_)
                    | Expression::NullLiteral(_)
                    | Expression::RegExpLiteral(_)
                    | Expression::BigIntLiteral(_)
            ),
        },
        _ => true,
    }
}

/// A function's name as an identifier or a chain of `.name` member accesses (`g.y`).
#[derive(Debug, PartialEq)]
enum Path {
    Identifier(String),
    Member(Box<Path>, String),
}

impl Path {
    fn of_expression(e: &Expression) -> Option<Path> {
        match e {
            Expression::Identifier(i) => Some(Path::Identifier(i.name.to_string())),
            Expression::StaticMemberExpression(m) => Some(Path::Member(
                Box::new(Path::of_expression(&m.object)?),
                m.property.name.to_string(),
            )),
            _ => None,
        }
    }

    fn of_target(t: &AssignmentTarget) -> Option<Path> {
        match t {
            AssignmentTarget::AssignmentTargetIdentifier(i) => {
                Some(Path::Identifier(i.name.to_string()))
            }
            AssignmentTarget::StaticMemberExpression(m) => Some(Path::Member(
                Box::new(Path::of_expression(&m.object)?),
                m.property.name.to_string(),
            )),
            _ => None,
        }
    }

    /// ejs `matchesStructure` against the helper's identifier: the same names, ignoring
    /// `optional`.
    fn matches(&self, e: &Expression) -> bool {
        match (self, e) {
            (Path::Identifier(n), Expression::Identifier(i)) => i.name.as_str() == n,
            (Path::Member(o, n), Expression::StaticMemberExpression(m)) => {
                m.property.name.as_str() == n && o.matches(&m.object)
            }
            _ => false,
        }
    }
}

/// ejs `findPrototypeHelpers`: functions assigned at the top (`g.y = function(a, b){…}`) with a
/// direct `X.prototype = …` statement, i.e. the inheritance helpers. Calls to them set up the
/// classes that top-level code instantiates (player 4478f82b, 08.12.2026: `var szb = new iD`), so
/// they are kept.
fn prototype_helpers(statements: &[Statement]) -> Vec<Path> {
    statements
        .iter()
        .filter_map(|c| {
            let Statement::ExpressionStatement(e) = c else {
                return None;
            };
            let Expression::AssignmentExpression(a) = &e.expression else {
                return None;
            };
            let Expression::FunctionExpression(f) = &a.right else {
                return None;
            };
            let sets_prototype = f.body.as_deref()?.statements.iter().any(|line| {
                let Statement::ExpressionStatement(e) = line else {
                    return false;
                };
                matches!(&e.expression, Expression::AssignmentExpression(x)
                    if matches!(&x.left, AssignmentTarget::StaticMemberExpression(m)
                        if m.property.name == "prototype"))
            });
            if sets_prototype {
                Path::of_target(&a.left)
            } else {
                None
            }
        })
        .collect()
}

/// ejs `nsig.ts` `extract`: if the statement defines a function and one of the direct statements
/// of its body is `X.y("alr", "yes")`, returns the function's name (or where it is assigned).
fn candidate_name(c: &Statement) -> Option<Span> {
    match c {
        // `name = function(){…}` (name: identifier or member expression; not async).
        Statement::ExpressionStatement(e) => {
            let Expression::AssignmentExpression(a) = &e.expression else {
                return None;
            };
            if a.operator != AssignmentOperator::Assign {
                return None;
            }
            let target_ok = matches!(
                a.left,
                AssignmentTarget::AssignmentTargetIdentifier(_)
                    | AssignmentTarget::StaticMemberExpression(_)
                    | AssignmentTarget::ComputedMemberExpression(_)
                    | AssignmentTarget::PrivateFieldExpression(_)
            );
            let Expression::FunctionExpression(f) = &a.right else {
                return None;
            };
            if !target_ok || f.r#async {
                return None;
            }
            let body = f.body.as_deref()?;
            is_marked(&body.statements).then(|| a.left.span())
        }
        // `function name(){…}` (not async).
        Statement::FunctionDeclaration(f) => {
            if f.r#async {
                return None;
            }
            let name = f.id.as_ref()?;
            let body = f.body.as_deref()?;
            is_marked(&body.statements).then_some(name.span)
        }
        // `var a = function(){…}, b = …`: if at least one declarator is a non-async function
        // expression, every declarator with a body is tried in order (ejs: `init.body.body`).
        Statement::VariableDeclaration(v) => {
            let ok = v
                .declarations
                .iter()
                .any(|d| matches!(&d.init, Some(Expression::FunctionExpression(f)) if !f.r#async));
            if !ok {
                return None;
            }
            v.declarations.iter().find_map(|d| {
                let statements = match &d.init {
                    Some(Expression::FunctionExpression(f)) => &f.body.as_deref()?.statements,
                    Some(Expression::ArrowFunctionExpression(f)) => match &f.body {
                        ArrowFunctionBody::FunctionBody(b) => &b.statements,
                        _ => return None,
                    },
                    _ => return None,
                };
                is_marked(statements).then(|| d.id.span())
            })
        }
        _ => None,
    }
}

/// ejs `nsig.ts` `asdasd` pattern: `X.y("alr", "yes");` (X an identifier, no optional chaining).
fn is_marked(statements: &[Statement]) -> bool {
    statements.iter().any(|c| {
        let Statement::ExpressionStatement(e) = c else {
            return false;
        };
        let Expression::CallExpression(call) = &e.expression else {
            return false;
        };
        let object_ok = match &call.callee {
            Expression::StaticMemberExpression(m) => {
                !m.optional && matches!(m.object, Expression::Identifier(_))
            }
            Expression::ComputedMemberExpression(m) => {
                !m.optional && matches!(m.object, Expression::Identifier(_))
            }
            Expression::PrivateFieldExpression(m) => {
                !m.optional && matches!(m.object, Expression::Identifier(_))
            }
            _ => false,
        };
        let string = |a: &Argument, expected: &str| {
            matches!(a, Argument::StringLiteral(s) if s.value.as_str() == Some(expected))
        };
        object_ok
            && !call.optional
            && call.arguments.len() == 2
            && string(&call.arguments[0], "alr")
            && string(&call.arguments[1], "yes")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_statement_structure_and_patterns() {
        let script = r#"var _yt_player={};(function(g){var window=this;
var Q={set:function(a,b){this.v[a]=b}};
g.Fa=function(a,b,c){var d={v:{s:c},set:function(k,v){this.v[k]=v},get:function(k){return this.v[k]},don:function(){this.v.n=this.v.n+"!"}};Q.x("alr","yes");return d};
async function Hb(a){Q.x("alr","yes")}
function Kb(a){Q.x("alr","no")}
console.log("side effect");
"plain";
var Z=function(){Q.x("alr","yes")},Y=5;
})(_yt_player);"#;
        let o = preprocess(script).unwrap();
        assert_eq!(o.candidates, vec!["g.Fa".to_owned(), "Z".to_owned()]);
        assert!(!o.code.contains("var window=this"));
        assert!(!o.code.contains("side effect"));
        assert!(o.code.contains("\"plain\";"));
        assert!(o.code.contains("_result.sig ="));
        assert!(o.code.trim_end().ends_with("})(_yt_player);"));
    }

    #[test]
    fn calls_of_prototype_helpers_are_kept() {
        let script = r#"var _yt_player={};(function(g){var window=this;
g.y=function(a,b){function c(){}c.prototype=b.prototype;a.prototype=new c};
var h=function(a){a.x=1};
g.Q=function(){};g.Q.prototype.on=function(){return 1};
var iD=function(){};
g.y(iD,g.Q);
h(iD);
g.z(iD);
var szb=new iD;
var Z=function(){Q.x("alr","yes")};
})(_yt_player);"#;
        let o = preprocess(script).unwrap();
        assert!(o.code.contains("g.y(iD,g.Q);"), "{}", o.code);
        assert!(!o.code.contains("h(iD);"));
        assert!(!o.code.contains("g.z(iD);"));
    }

    #[test]
    fn one_statement_structure() {
        let script =
            "(function(){'use strict';var a=function(){b.c(\"alr\",\"yes\")};}).call(this);";
        let o = preprocess(script).unwrap();
        assert_eq!(o.candidates, vec!["a".to_owned()]);
        assert!(o.code.contains("'use strict'"));
    }

    #[test]
    fn error_without_structure_or_candidate() {
        assert!(preprocess("var a=1;var b=2;var c=3;").is_err());
        assert!(preprocess("(function(){var a=1;}).call(this);").is_err());
        assert!(preprocess("(function(){").is_err());
    }
}
